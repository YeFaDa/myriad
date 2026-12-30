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

use myriad_wire::{ModelInfo, Provider};
use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::{Agent, AgentEvent, TurnOutcome};
use crate::control::{ENTER_PLAN_MODE, EXIT_PLAN_MODE, EnterPlanMode, ExitPlanMode};

fn deserialize_normalized_effort<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|s| myriad_wire::normalize_reasoning_effort(&s)))
}

/// Structured model selection: provider + model id + optional thinking effort.
///
/// There is deliberately no `model:effort` string syntax: effort always
/// travels as its own field so no information is lost between layers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_normalized_effort"
    )]
    pub reasoning_effort: Option<String>,
}

impl ModelSpec {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            provider: None,
            model: model.into(),
            reasoning_effort: None,
        }
    }

    /// Parse only the `provider/model` prefix form; a `:` is part of the
    /// model id, never an effort separator.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        anyhow::ensure!(!trimmed.is_empty(), "model specification cannot be empty");

        let (provider, model) = match trimmed.split_once('/') {
            Some((p, r)) if !p.trim().is_empty() && !r.trim().is_empty() => {
                (Some(p.trim().to_string()), r.trim())
            }
            Some(_) => {
                anyhow::bail!("invalid model spec `{raw}` (expected `model` or `provider/model`)")
            }
            None => (None, trimmed),
        };

        anyhow::ensure!(!model.is_empty(), "model id cannot be empty in `{raw}`");
        Ok(Self {
            provider,
            model: model.to_string(),
            reasoning_effort: None,
        })
    }

    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        self
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort =
            effort.and_then(|effort| myriad_wire::normalize_reasoning_effort(&effort));
        self
    }

    /// Normalize `provider`, `model`, and `reasoning_effort`, rejecting blank models.
    pub fn normalized(mut self) -> anyhow::Result<Self> {
        self.model = self.model.trim().to_string();
        anyhow::ensure!(!self.model.is_empty(), "model id cannot be empty");
        self.provider = self
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        self.reasoning_effort = self
            .reasoning_effort
            .as_deref()
            .and_then(myriad_wire::normalize_reasoning_effort);
        Ok(self)
    }

    /// Read a model selection from JSON: a structured
    /// `{provider?, model, reasoning_effort?}` object or a plain model id.
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::String(raw) => Self::parse(raw).ok(),
            serde_json::Value::Object(_) => serde_json::from_value::<Self>(value.clone())
                .ok()
                .and_then(|spec| spec.normalized().ok()),
            _ => None,
        }
    }

    /// Human label: `provider/model`, never including the effort.
    pub fn label(&self) -> String {
        match &self.provider {
            Some(provider) => format!("{provider}/{}", self.model),
            None => self.model.clone(),
        }
    }

    /// Validate `reasoning_effort` against an optional catalog effort ladder:
    /// - `advertised == None` (catalog missing or model unlisted): retain normalized effort.
    /// - `advertised == Some(levels)`: keep only exact advertised levels (including empty
    ///   `[]`, which drops any effort to `None`).
    pub fn validate_effort(&mut self, advertised: Option<&[String]>) {
        self.reasoning_effort = myriad_wire::validate_effort_against_levels(
            self.reasoning_effort.as_deref(),
            advertised,
        );
    }

    /// Validate `reasoning_effort` against the target model in `catalog`.
    pub fn validate_in_catalog(&mut self, catalog: &[ModelInfo]) {
        self.reasoning_effort = myriad_wire::validate_reasoning_effort(
            self.reasoning_effort.as_deref(),
            catalog,
            &self.model,
        );
    }
}

impl fmt::Display for ModelSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(provider) = &self.provider {
            write!(f, "{provider}/")?;
        }
        write!(f, "{}", self.model)
    }
}

/// Persisted `/orch` dual-model and active single-model configuration
/// (`~/.config/myriad/orchestrator.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SavedOrchConfig {
    pub enabled: bool,
    pub planner: Option<ModelSpec>,
    pub executor: Option<ModelSpec>,
    pub model: Option<ModelSpec>,
}

impl SavedOrchConfig {
    pub fn default_path() -> PathBuf {
        crate::config::Config::default_path()
            .parent()
            .map(|dir| dir.join("orchestrator.json"))
            .unwrap_or_else(|| crate::session::default_home().join("orchestrator.json"))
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
    /// Config-level provider key this slot was resolved against (e.g.
    /// `opencode-go`), if known. Used when recording/restoring sessions so we
    /// never persist the wire-protocol name (`openai`/`anthropic`/`responses`)
    /// which is not a resolvable config key.
    pub provider_name: Option<String>,
    pub model: String,
    pub reasoning_effort: Option<String>,
    /// Runtime capabilities belong to the provider/model pair, not the session.
    pub effort_levels: Option<Vec<String>>,
    /// Context window from the live catalog, when known. Workers and subagents
    /// inherit this so their compaction is not silently disabled.
    pub context_limit: Option<u64>,
}

impl ModelSlot {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            provider_name: None,
            model: model.into(),
            reasoning_effort: None,
            effort_levels: None,
            context_limit: None,
        }
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort =
            effort.and_then(|effort| myriad_wire::normalize_reasoning_effort(&effort));
        self
    }

    pub fn with_provider_name(mut self, provider_name: Option<String>) -> Self {
        self.provider_name = provider_name;
        self
    }

    pub fn with_effort_levels(mut self, levels: Option<Vec<String>>) -> Self {
        self.effort_levels = levels;
        self
    }

    fn activate(&self, agent: &mut Agent) {
        agent.set_provider(self.provider.clone());
        agent.set_model(self.model.clone());
        agent.set_effort_levels(self.effort_levels.clone());
        agent.set_reasoning_effort(self.reasoning_effort.clone());
        agent.set_context_limit(self.context_limit);
    }

    pub fn with_context_limit(mut self, context_limit: Option<u64>) -> Self {
        self.context_limit = context_limit;
        self
    }

    pub fn display_label(&self) -> String {
        match &self.reasoning_effort {
            Some(eff) => format!("{} ({eff})", self.model),
            None => self.model.clone(),
        }
    }

    /// Lossless structured form of this slot (provider + model + effort).
    pub fn spec(&self) -> ModelSpec {
        ModelSpec::new(self.model.clone())
            .with_provider(self.provider_name.clone())
            .with_effort(self.reasoning_effort.clone())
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
                "Symbols".into(),
                "Glob".into(),
                "web_search".into(),
                "web_fetch".into(),
                "Subagent".into(),
                "Swarm".into(),
                "context".into(),
                "memory".into(),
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

/// Whether a finished turn outcome is a user interrupt rather than a
/// completed (or failed) turn.
fn is_interrupted_outcome(outcome: &TurnOutcome) -> bool {
    matches!(&outcome.stop_reason, myriad_wire::StopReason::Other(reason) if reason == "interrupted")
}

/// Whether a tool result is the synthetic interrupt placeholder emitted by
/// the agent loop when the user cancels mid-tool.
fn is_interrupted_tool_result(result: &myriad_tools::registry::ToolResult) -> bool {
    result.is_error && result.content.trim() == "interrupted by user"
}

struct RouteRestore {
    active: ModelSlot,
    planner: ModelSlot,
    executor: ModelSlot,
}

/// Drives an [`Agent`] through normal single-model mode or Plan <-> Execute dual-model phases.
pub struct Orchestrator {
    restore_route: Option<RouteRestore>,
    adaptive: bool,
    budget_spec: myriad_tools::budget::BudgetSpec,
    agent: Agent,
    single: ModelSlot,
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
    free_mode: bool,
    free_mode_flag: Arc<AtomicBool>,
    active_slot: Arc<RwLock<ModelSlot>>,
}

impl Orchestrator {
    pub fn new(mut agent: Agent, guardrails: Guardrails) -> Self {
        agent.tools_mut().push(Box::new(EnterPlanMode));
        agent.tools_mut().push(Box::new(ExitPlanMode));
        let slot = ModelSlot::new(agent.provider().clone(), agent.model())
            .with_effort(agent.reasoning_effort().map(str::to_string))
            .with_effort_levels(agent.effort_levels().map(<[String]>::to_vec))
            .with_context_limit(agent.context_limit());
        let active_slot = Arc::new(RwLock::new(slot.clone()));
        let mut orchestrator = Self {
            restore_route: None,
            adaptive: true,
            budget_spec: myriad_tools::budget::BudgetSpec::default(),
            agent,
            single: slot.clone(),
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
            free_mode: false,
            free_mode_flag: Arc::new(AtomicBool::new(false)),
            active_slot,
        };
        orchestrator.apply_mode();
        orchestrator
    }

    /// Enable or disable adaptive routing in single-model Execute mode.
    pub fn with_adaptive(mut self, adaptive: bool) -> Self {
        self.adaptive = adaptive;
        self
    }

    pub fn set_adaptive(&mut self, adaptive: bool) {
        self.adaptive = adaptive;
    }

    pub fn is_adaptive(&self) -> bool {
        self.adaptive
    }

    /// Configure the per-turn shared budget applied on [`Self::begin_user_turn`].
    pub fn with_budget_spec(mut self, spec: myriad_tools::budget::BudgetSpec) -> Self {
        self.budget_spec = spec;
        self
    }

    pub fn set_budget_spec(&mut self, spec: myriad_tools::budget::BudgetSpec) {
        self.budget_spec = spec;
    }

    /// Enable or disable dual-model orchestration (`false` = normal single-model Agent).
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.set_enabled(enabled);
        self
    }

    /// Annotate the initial single-model roles with their config-level
    /// provider key before any model switch. Without this, bare model ids can
    /// be resumed against whichever provider happens to be selected later.
    pub fn with_provider_name(mut self, provider_name: impl Into<String>) -> Self {
        let provider_name = provider_name.into();
        if self.single.provider_name.is_none() && self.single.model == self.agent.model() {
            self.single.provider_name = Some(provider_name.clone());
        }
        if self.planner.provider_name.is_none() && self.planner.model == self.agent.model() {
            self.planner.provider_name = Some(provider_name.clone());
        }
        if self.executor.provider_name.is_none() && self.executor.model == self.agent.model() {
            self.executor.provider_name = Some(provider_name.clone());
        }
        if let Ok(mut active) = self.active_slot.write()
            && active.model == self.agent.model()
            && active.provider_name.is_none()
        {
            active.provider_name = Some(provider_name);
        }
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        let leaving_roles = self.enabled && !enabled;
        self.enabled = enabled;
        if leaving_roles {
            self.set_single_slot(self.single.clone());
        }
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

    /// Free (shell-first) harness mode: the tool policy is decoupled from the
    /// Plan/Execute model slots. The active slot's model/effort still apply,
    /// but no planner/executor script or handoff tools are imposed — the
    /// model decides its own workflow (Freehand-style). Best for frontier
    /// models; preset Plan/Execute remains the guardrail for weaker ones.
    pub fn set_free_mode(&mut self, free: bool) {
        self.free_mode = free;
        if free {
            // Free mode is the writable, shell-first policy. Keep the mode
            // label aligned with the actual tool policy instead of leaving a
            // stale Plan badge on a turn that can edit files.
            self.mode = Mode::Execute;
        }
        // Toggling free mode (either way) drops any stale plan-review
        // state so a plan recorded under the other regime cannot leak in.
        self.pending_review_reason = None;
        self.pending_review_note = None;
        self.last_plan = None;
        self.apply_mode();
    }

    /// Force a return to Plan mode after a guardrail limit fired. Exits
    /// free mode for real (not just the `mode` field) so the Plan tool
    /// policy applies and `plan_mode_flag` reads true; stale plan/review
    /// state from free mode is cleared before the fresh review is recorded.
    fn force_return_to_plan(&mut self, reason: &str, note: String) {
        let was_free = self.free_mode;
        self.free_mode = false;
        self.free_mode_flag.store(false, Ordering::SeqCst);
        if was_free {
            self.last_plan = None;
        }
        self.pending_review_reason = Some(reason.to_string());
        self.pending_review_note = Some(note);
        self.set_mode(Mode::Plan);
    }

    pub fn is_free_mode(&self) -> bool {
        self.free_mode
    }

    pub fn free_mode_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.free_mode_flag)
    }

    /// Shared handle to the currently active [`ModelSlot`] (tracks model switches
    /// and Plan ↔ Execute role swaps in real time).
    pub fn active_slot(&self) -> Arc<RwLock<ModelSlot>> {
        Arc::clone(&self.active_slot)
    }

    /// Keep the parent, handoff slot and delegated work on the same validated
    /// selection even when the provider refreshes its catalog mid-session.
    pub fn refresh_active_capabilities(&mut self, catalog: &[ModelInfo]) {
        let model = self.agent.model();
        let info = catalog.iter().find(|info| info.id == model);
        let levels = if let Some(info) = info {
            self.agent.set_context_limit(info.context_limit);
            Some(info.normalized_reasoning_efforts())
        } else {
            let levels = myriad_wire::models::resolve_reasoning_efforts(model, None);
            (!levels.is_empty()).then_some(levels)
        };
        self.agent.set_effort_levels(levels.clone());
        let mut live = self.active_slot.write().unwrap();
        live.effort_levels = levels;
        live.reasoning_effort = self.agent.reasoning_effort().map(str::to_owned);
        live.context_limit = self.agent.context_limit();
        if self.enabled && !self.free_mode {
            match self.mode {
                Mode::Plan => self.planner = live.clone(),
                Mode::Execute => self.executor = live.clone(),
            }
        } else if !self.enabled || self.single.spec() == live.spec() {
            self.single = live.clone();
        }
    }

    /// Update the active model slot: in single-model mode updates the agent
    /// directly; in `/orch` dual-model mode updates the currently active role
    /// (`planner` in Plan mode, `executor` in Execute mode).
    pub fn set_active_slot(&mut self, slot: ModelSlot) {
        if self.enabled && !self.free_mode {
            match self.mode {
                Mode::Plan => self.planner = slot,
                Mode::Execute => self.executor = slot,
            }
            self.apply_mode();
        } else {
            self.set_single_slot(slot);
        }
    }

    /// Restore the standalone selection even when a role currently owns the agent.
    pub fn set_single_slot(&mut self, slot: ModelSlot) {
        self.single = slot.clone();
        if !self.enabled || self.free_mode {
            slot.activate(&mut self.agent);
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

    /// The UI reflects the active tool policy even when role slots are configured.
    pub fn mode_label(&self) -> String {
        if self.is_free_mode() {
            "free".into()
        } else {
            self.mode().to_string()
        }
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
        self.mode = if self.enabled || meta.mode.as_deref() == Some("plan") {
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
        self.free_mode = false;
        self.apply_mode();
        if !self.enabled {
            self.set_single_slot(self.single.clone());
        }
    }

    /// Persist current per-session orchestrator, model, agent, and swarm flags.
    pub fn sync_session_meta(
        &mut self,
        agent_name: Option<&str>,
        swarm_active: Option<bool>,
    ) -> anyhow::Result<()> {
        // Temporary routing and role changes must never become the user's
        // standalone selection, including a checkpoint taken mid-handoff.
        let temporary = self.restore_route.as_ref();
        let orch_enabled = self.enabled && temporary.is_none();
        let planner = Some(temporary.map_or(&self.planner, |r| &r.planner).spec());
        let executor = Some(temporary.map_or(&self.executor, |r| &r.executor).spec());
        let model = Some(self.single.spec());
        let mode = Some(
            if temporary.is_some() {
                Mode::Execute
            } else {
                self.mode
            }
            .to_string(),
        );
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
        self.free_mode_flag.store(self.free_mode, Ordering::SeqCst);
        if self.free_mode {
            self.plan_mode_flag.store(false, Ordering::SeqCst);
            // Model/effort follow the active slot; only the *tool policy*
            // and instructions differ from preset modes.
            let slot = self.active_slot.read().unwrap().clone();
            slot.activate(&mut self.agent);
            *self.active_slot.write().unwrap() = slot;
            self.agent.set_dispatch_allowlist(Some(
                [
                    "Bash",
                    "Read",
                    "Grep",
                    "Symbols",
                    "Glob",
                    "Edit",
                    "Write",
                    "apply_patch",
                    "web_search",
                    "web_fetch",
                    "context",
                    "memory",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ));
            self.agent.set_dispatch_denylist(Some(vec![
                ENTER_PLAN_MODE.to_string(),
                EXIT_PLAN_MODE.to_string(),
                "Subagent".to_string(),
                "Swarm".to_string(),
            ]));
            self.agent.set_turn_suffix(Some(
                "<free_mode>\n\
                 Shell-first mode: decide your own workflow and tool choices; no planner/executor script is imposed. Prefer Bash for exploration and verification, file tools for precise edits. Manage your own context with the context meta-tool and scratchpad notes when a session gets long. Verify results with real commands before claiming done.\n\
                 </free_mode>"
                    .to_string(),
            ));
            return;
        }
        if !self.enabled {
            match self.mode {
                Mode::Plan => {
                    self.plan_mode_flag.store(true, Ordering::SeqCst);
                    self.agent
                        .set_dispatch_allowlist(Some(self.guardrails.read_only_tools.clone()));
                    self.agent.set_turn_suffix(Some(
                        "<plan_mode>\nRead-only Plan mode is active. Write tools (Edit, Write, apply_patch, Bash) and handoff tools are disabled at dispatch.\n</plan_mode>".to_string(),
                    ));
                }
                Mode::Execute => {
                    self.plan_mode_flag.store(false, Ordering::SeqCst);
                    self.agent.set_dispatch_allowlist(None);
                    self.agent.set_turn_suffix(None);
                }
            }
            self.agent.set_dispatch_denylist(Some(vec![
                ENTER_PLAN_MODE.to_string(),
                EXIT_PLAN_MODE.to_string(),
            ]));
            return;
        }

        match self.mode {
            Mode::Plan => {
                self.plan_mode_flag.store(true, Ordering::SeqCst);
                let mut allowed = self.guardrails.read_only_tools.clone();
                allowed.push(EXIT_PLAN_MODE.to_string());
                self.planner.activate(&mut self.agent);
                *self.active_slot.write().unwrap() = self.planner.clone();
                self.agent.set_dispatch_allowlist(Some(allowed));
                self.agent.set_dispatch_denylist(None);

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
                self.executor.activate(&mut self.agent);
                *self.active_slot.write().unwrap() = self.executor.clone();
                self.agent.set_dispatch_allowlist(None);
                self.agent
                    .set_dispatch_denylist(Some(vec![EXIT_PLAN_MODE.to_string()]));
                let plan = self.last_plan.as_deref().unwrap_or(
                    "(No explicit plan recorded; carry out the user request carefully.)",
                );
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

    /// Run one user turn, following tool calls until the model stops.
    pub async fn turn(
        &mut self,
        input: impl Into<String>,
        on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        self.turn_with_blocks(vec![myriad_wire::ContentBlock::text(input)], on_event)
            .await
    }

    /// Run one user turn with arbitrary content blocks (e.g. text + images).
    pub async fn turn_with_blocks(
        &mut self,
        mut blocks: Vec<myriad_wire::ContentBlock>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        self.last_handoff = None;
        if let Some(myriad_wire::ContentBlock::Text(text)) = blocks.first_mut() {
            let (requested, goal) =
                crate::routing::command(text).map_err(OrchestratorError::Agent)?;
            if requested.is_some() {
                *text = goal.to_owned();
            }
        }
        let phase = if self.free_mode {
            "Free"
        } else if self.mode == Mode::Plan {
            "Plan"
        } else {
            "Execute"
        };
        let mut event = if let Some(route) = &self.agent.route {
            route.event(phase, self.agent.model())
        } else {
            let (label, reason) = if self.free_mode {
                ("Free", "Model controls the workflow")
            } else if self.enabled {
                ("Plan → Execute", "Configured planner and executor")
            } else if self.mode == Mode::Plan {
                ("Read only", "Plan permissions are active")
            } else {
                ("Standard", "Using the current session policy")
            };
            crate::routing::RouteEvent {
                label: label.into(),
                source: "Session".into(),
                reason: reason.into(),
                phase: phase.into(),
                model: self.agent.model().into(),
            }
        };
        if self.enabled
            && !self.free_mode
            && self.mode == Mode::Plan
            && let Some(reason) = self.pending_review_reason.as_deref()
        {
            event.phase = "Review".into();
            event.reason = match reason {
                "step_limit" => "Execution reached the step limit",
                "consecutive_failures" => "Repeated tool failures require a revised plan",
                "executor_requested" => "Executor requested a revised plan",
                "user_interrupt" => "Review partial work after interruption",
                other => other,
            }
            .into();
        }
        on_event(AgentEvent::Routing(event));
        if !self.enabled {
            return self
                .agent
                .run_turn_with_blocks(blocks, on_event)
                .await
                .map_err(OrchestratorError::Agent);
        }

        // Guardrails also bind in free mode: `begin_user_turn` parks the
        // mode at Plan every turn, but the free-mode tool policy is not a
        // plan — without this condition the step budget could never fire
        // there (the handoff tools that would leave Plan are denylisted).
        let guardrails_active = self.mode == Mode::Execute || self.free_mode;
        if guardrails_active && self.steps >= self.guardrails.max_steps {
            self.force_return_to_plan(
                "step_limit",
                format!(
                    "Execute step budget ({}) exhausted.",
                    self.guardrails.max_steps
                ),
            );
            return Err(OrchestratorError::StepLimit {
                max: self.guardrails.max_steps,
            });
        }

        let mut tool_steps = 0usize;
        let mut tool_failures = 0usize;
        let mut interrupted_tool = false;
        let mut concluding = false;
        let mut pending_mode: Option<Mode> = None;
        let mut pending_plan: Option<String> = None;
        let mut pending_reason: Option<String> = None;

        let result = {
            let agent = &mut self.agent;
            agent
                .run_turn_with_blocks(blocks, |event| {
                    if let AgentEvent::Watchdog(report) = &event
                        && report.stage == crate::watchdog::Stage::Answering
                    {
                        concluding = true;
                    }
                    if let AgentEvent::ToolCallFinished { name, result, .. } = &event {
                        tool_steps += 1;
                        if is_interrupted_tool_result(result) {
                            // Synthetic interrupt result: never a tool failure.
                            interrupted_tool = true;
                        } else if result.is_error {
                            tool_failures += 1;
                        } else {
                            tool_failures = 0;
                        }
                        // Only a successful handoff switches modes: a denied
                        // `exit_plan_mode` (e.g. denylisted in Execute/free)
                        // must not adopt its error text as the plan or reset
                        // the step budget.
                        if !result.is_error && name == EXIT_PLAN_MODE {
                            pending_mode = Some(Mode::Execute);
                            pending_plan = Some(result.content.clone());
                        } else if !result.is_error && name == ENTER_PLAN_MODE {
                            pending_mode = Some(Mode::Plan);
                            pending_reason = Some(result.content.clone());
                        }
                    }
                    on_event(event);
                })
                .await
        };

        if guardrails_active {
            self.steps += tool_steps.max(1);
        } else {
            // Consumed any pending review on this Plan turn.
            self.pending_review_reason = None;
            self.pending_review_note = None;
        }

        // A watchdog conclusion or pause must not trigger another slot or handoff.
        if concluding {
            self.last_handoff = None;
            return result.map_err(OrchestratorError::Agent);
        }
        if let Ok(outcome) = &result
            && matches!(&outcome.stop_reason, myriad_wire::StopReason::Other(reason)
                if reason == "reasoning_paused" || reason == "stagnation" || reason.starts_with("doom_loop:"))
        {
            self.last_handoff = None;
            return Ok(outcome.clone());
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
                if interrupted_tool || is_interrupted_outcome(&outcome) {
                    // A user interrupt is not a failure: it must neither
                    // count toward the failure limit nor be converted into
                    // a FailureLimit error.
                    return Ok(outcome);
                }
                if tool_failures >= self.guardrails.max_consecutive_failures
                    && (self.mode == Mode::Execute || self.free_mode)
                {
                    self.consecutive_failures = tool_failures;
                    self.force_return_to_plan(
                        "consecutive_failures",
                        format!(
                            "{tool_failures} consecutive tool failures occurred during execution."
                        ),
                    );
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
                    let last = error.to_string();
                    self.force_return_to_plan("consecutive_failures", last.clone());
                    Err(OrchestratorError::FailureLimit {
                        failures: self.consecutive_failures,
                        last,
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

    pub const MAX_HANDOFFS: usize = 2;

    pub fn continuation(
        &mut self,
        round: usize,
        error: Option<&OrchestratorError>,
    ) -> Option<(Mode, &'static str)> {
        if !self.enabled || round >= Self::MAX_HANDOFFS {
            return None;
        }
        match error {
            Some(OrchestratorError::StepLimit { .. } | OrchestratorError::FailureLimit { .. }) => {
                Some((
                    self.mode,
                    concat!(
                        "Review the guardrail pause above, inspect what was completed, and either ",
                        "hand off a corrected continuation plan via `exit_plan_mode` or report the block to the user."
                    ),
                ))
            }
            Some(_) => None,
            None => {
                let mode = self.take_last_handoff()?;
                let prompt = match mode {
                    Mode::Execute => {
                        "Plan approved. Execute the plan in order and verify each check."
                    }
                    Mode::Plan => {
                        "Review the execution report above and provide an updated continuation plan or final answer."
                    }
                };
                Some((mode, prompt))
            }
        }
    }

    /// Driver for non-interactive clients. Streaming clients use the same
    /// continuation policy but refresh UI state between handoffs.
    pub async fn run_goal(
        &mut self,
        input: &str,
        mut emit: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        self.begin_goal(input);
        let mut prompt = input;
        let mut total = myriad_wire::Usage::default();
        let mut elapsed = 0u64;
        let mut round = 0;
        loop {
            let mut outcome = self.turn(prompt, &mut emit).await;
            if let Ok(out) = &mut outcome {
                total.input_tokens += out.usage.input_tokens;
                total.output_tokens += out.usage.output_tokens;
                total.cache_read_tokens += out.usage.cache_read_tokens;
                total.cache_write_tokens += out.usage.cache_write_tokens;
                total.reasoning_tokens += out.usage.reasoning_tokens;
                elapsed = elapsed.saturating_add(out.elapsed_ms);
                out.elapsed_ms = elapsed;
                out.usage = total.clone();
                if is_interrupted_outcome(out) {
                    self.on_user_interrupt();
                    return outcome;
                }
            }
            if let Some((_, next)) = self.continuation(round, outcome.as_ref().err()) {
                prompt = next;
                round += 1;
            } else {
                self.finish_user_turn();
                return outcome;
            }
        }
    }

    pub fn begin_goal(&mut self, goal: &str) {
        let adaptive = crate::config::parse_env_bool("MYRIAD_ADAPTIVE").unwrap_or(self.adaptive);
        self.begin_routed(goal, adaptive);
    }

    fn begin_routed(&mut self, goal: &str, adaptive: bool) {
        self.begin_user_turn();
        self.agent.route = None;
        let Ok((requested, task)) = crate::routing::command(goal) else {
            return;
        };
        let manual_swarm = goal.split_whitespace().next() == Some("/swarm");
        // The legacy /swarm directive can also run one worker. Its own budget
        // enforcement still applies when parallel routing is unavailable.
        if manual_swarm && self.agent.budget().available_workers() < 2 {
            return;
        }
        let explicit = requested.is_some() || manual_swarm;
        // Existing permissions and explicitly configured role models always win.
        if self.free_mode
            || (!self.enabled && self.mode == Mode::Plan)
            || (!explicit && (!adaptive || goal.trim_start().starts_with('/')))
        {
            return;
        }
        let name = requested.unwrap_or(if manual_swarm { "parallel" } else { "auto" });
        let route = crate::routing::Route::select(
            task,
            name,
            self.enabled,
            self.agent.prefer_serial(),
            self.agent.budget().available_workers() >= 2,
            self.agent.git_workspace(),
        );
        let temporary = route.planned && !self.enabled;
        self.agent.route = Some(route);
        if temporary {
            let current = self.active_slot.read().unwrap().clone();
            self.restore_route = Some(RouteRestore {
                active: current.clone(),
                planner: self.planner.clone(),
                executor: self.executor.clone(),
            });
            self.planner = current.clone();
            self.executor = current;
            self.set_enabled(true);
            self.set_mode(Mode::Plan);
        }
    }

    fn end_route(&mut self) {
        self.agent.route = None;
        if let Some(restore) = self.restore_route.take() {
            self.planner = restore.planner;
            self.executor = restore.executor;
            self.mode = Mode::Execute;
            self.set_enabled(false);
            self.set_active_slot(restore.active);
        }
    }

    pub fn begin_user_turn(&mut self) {
        self.agent
            .set_budget(Arc::new(myriad_tools::budget::Budget::from_spec(
                &self.budget_spec,
            )));
        if !self.enabled {
            return;
        }
        if self.free_mode {
            return;
        }
        let consumed_interrupt = self.pending_review_reason.as_deref() == Some("user_interrupt");
        if !consumed_interrupt {
            self.pending_review_reason = None;
            self.pending_review_note = None;
        }
        self.mode = Mode::Plan;
        self.apply_mode();
        if consumed_interrupt {
            self.pending_review_reason = None;
            self.pending_review_note = None;
        }
    }

    /// Immediately return to Planner when the user interrupts an in-flight turn.
    pub fn on_user_interrupt(&mut self) {
        self.end_route();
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
        self.end_route();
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
    use futures_util::StreamExt;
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

    #[test]
    fn standalone_effort_survives_role_switches_and_temporary_routing() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default())
            .with_enabled(false);
        let slot = |effort: &str| {
            ModelSlot::new(provider.clone(), "same")
                .with_effort(Some(effort.into()))
                .with_effort_levels(Some(vec![effort.to_owned()]))
        };
        orch.set_active_slot(slot("high"));
        orch.set_planner(slot("low"));
        orch.set_executor(slot("max"));
        orch.set_enabled(true);
        orch.set_mode(Mode::Plan);
        assert_eq!(orch.agent().reasoning_effort(), Some("low"));
        orch.set_mode(Mode::Execute);
        assert_eq!(orch.agent().reasoning_effort(), Some("max"));
        orch.sync_session_meta(None, None).unwrap();
        assert_eq!(
            orch.agent().session().meta().model,
            Some(slot("high").spec())
        );
        orch.set_enabled(false);
        assert_eq!(orch.agent().reasoning_effort(), Some("high"));
        assert_eq!(
            orch.agent().effort_levels(),
            slot("high").effort_levels.as_deref()
        );
        orch.begin_goal("/route plan check");
        assert!(orch.is_enabled());
        orch.sync_session_meta(None, None).unwrap();
        let meta = orch.agent().session().meta();
        assert!(!meta.orch_enabled);
        assert_eq!(meta.planner, Some(slot("low").spec()));
        assert_eq!(meta.executor, Some(slot("max").spec()));
        orch.finish_user_turn();
        assert_eq!(orch.agent().reasoning_effort(), Some("high"));
    }

    #[test]
    fn adaptive_scope_restores_slot_and_respects_explicit_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut orch = orchestrator_with(
            Arc::new(ScriptedProvider::new("test", vec![])),
            dir.path(),
            Guardrails::default(),
        )
        .with_enabled(false);
        orch.begin_routed("并行重构", true);
        assert!(orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Plan);
        orch.finish_user_turn();
        assert!(!orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Execute);
        orch.set_mode(Mode::Plan);
        orch.begin_routed("重构", true);
        assert!(!orch.is_enabled());
        assert!(orch.plan_mode_flag().load(Ordering::SeqCst));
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
    async fn answer_only_cancels_pending_handoff_and_keeps_planner() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "verified").unwrap();
        let planner = Arc::new(ScriptedProvider::new(
            "planner",
            vec![
                tool_round("exit", EXIT_PLAN_MODE, r#"{"plan":"check a"}"#),
                tool_round("r1", "Read", r#"{"path":"a"}"#),
                tool_round("r2", "Read", r#"{"path":"a"}"#),
                tool_round("r3", "Read", r#"{"path":"a"}"#),
                text_round("verified a"),
            ],
        ));
        let executor = Arc::new(ScriptedProvider::new("executor", vec![]));
        let mut orch = orchestrator_with(planner.clone(), dir.path(), Guardrails::default())
            .with_roles(
                ModelSlot::new(planner, "planner"),
                ModelSlot::new(executor, "executor"),
            );
        orch.begin_user_turn();
        let mut answering = false;
        let out = orch
            .turn("check a", |event| {
                if let AgentEvent::Watchdog(r) = event {
                    answering |= r.stage == crate::watchdog::Stage::Answering;
                }
            })
            .await
            .unwrap();
        assert!(answering);
        assert_eq!(out.text, "verified a");
        assert_eq!(orch.agent().model(), "planner");
        assert_eq!(orch.continuation(0, None), None);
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
        // Tool schemas stay stable across Plan <-> Execute for prompt caching;
        // write tools are rejected at dispatch time.
        let advertised = provider.advertised_tools();
        assert!(advertised.iter().any(|tool| tool == "Write"));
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

        let mut review = None;
        orchestrator
            .turn("review", |event| {
                if let AgentEvent::Routing(r) = event {
                    review = Some(r)
                }
            })
            .await
            .unwrap();
        let review = review.unwrap();
        assert_eq!(review.phase, "Review");
        assert!(review.reason.contains("step limit"));
        orchestrator.approve_plan();
        assert_eq!(orchestrator.mode(), Mode::Execute);
        assert_eq!(orchestrator.steps(), 0);
    }

    #[tokio::test]
    async fn dynamic_handoff_changes_guidance_and_blocks_new_spawns_only() {
        use myriad_tools::registry::{Tool, ToolResult, ToolSpec};
        use serde_json::{Value, json};
        struct Workers;
        #[async_trait]
        impl Tool for Workers {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "Swarm".into(),
                    description: "fixture".into(),
                    input_schema: json!({}),
                }
            }
            async fn run(&self, _: &ToolContext, args: Value) -> ToolResult {
                match args["action"].as_str().unwrap() {
                    "check" => ToolResult::ok(r#"{"passed":false}"#),
                    "compare" => {
                        ToolResult::ok(r#"{"candidates":[{"passed":true},{"passed":false}]}"#)
                    }
                    "wait" => ToolResult::ok("{}"),
                    _ => panic!("new worker should be blocked"),
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "test",
            vec![
                tool_round("p", "exit_plan_mode", r#"{"plan":"check both tasks"}"#),
                text_round("planned"),
                tool_round("a", "Swarm", r#"{"action":"check","task_id":"a"}"#),
                tool_round("b", "Swarm", r#"{"action":"check","task_id":"b"}"#),
                tool_round(
                    "c",
                    "Swarm",
                    r#"{"action":"compare","candidates":["a","b"]}"#,
                ),
                tool_round("d", "Swarm", r#"{"action":"spawn"}"#),
                tool_round("e", "Swarm", r#"{"action":"wait"}"#),
                text_round("reviewed"),
            ],
        ));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default())
            .with_enabled(true);
        orch.agent_mut().tools_mut().push(Box::new(Workers));
        let mut steps = vec![];
        let mut results = vec![];
        let out = orch
            .run_goal("/route parallel check modules", |e| match e {
                AgentEvent::Routing(r) => steps.push((r.phase, r.label)),
                AgentEvent::ToolCallFinished { name, result, .. } if name == "Swarm" => {
                    results.push(result.is_error)
                }
                _ => {}
            })
            .await
            .unwrap();
        assert_eq!(out.text, "reviewed");
        assert_eq!(
            steps
                .iter()
                .map(|(p, l)| (p.as_str(), l.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Plan", "Plan + Parallel"),
                ("Execute", "Plan + Parallel"),
                ("Execute", "Plan + Compare"),
                ("Execute", "Lead review")
            ]
        );
        assert_eq!(results, [false, false, false, true, false]);
        let requests = provider.requests.lock().unwrap();
        let req4 = format!("{:?}", requests[4].messages);
        assert!(req4.contains("two competing"), "{req4}");
        let req5 = format!("{:?}", requests[5].messages);
        assert!(req5.contains("No new workers"), "{req5}");
        assert_eq!(requests[4].system, requests[5].system);
        assert_eq!(orch.agent().cache_diagnostics().tools_breaks, 0);
        assert_eq!(orch.agent().cache_diagnostics().system_breaks, 0);
        assert!(orch.is_enabled() && orch.agent.route.is_none());
    }

    #[tokio::test]
    async fn parallel_route_spans_both_phases_and_restores_session() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "test",
            vec![
                tool_round("c1", "exit_plan_mode", r#"{"plan":"write a.txt"}"#),
                text_round("plan ready"),
                text_round("executed"),
            ],
        ));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default())
            .with_enabled(false);
        let mut phases = vec![];
        let out = orch
            .run_goal("/route parallel refactor and write a.txt", |event| {
                if let AgentEvent::Routing(r) = event {
                    assert_eq!(r.label, "Plan + Parallel");
                    phases.push(r.phase);
                }
            })
            .await
            .unwrap();
        assert_eq!(out.text, "executed");
        assert_eq!(phases, ["Plan", "Execute"]);
        assert!(!orch.is_enabled());
        assert!(orch.agent.route.is_none());
        let requests = provider.requests.lock().unwrap();
        let messages = format!("{:?}", requests[0].messages);
        assert!(messages.contains("write a.txt") && !messages.contains("/route parallel"));
    }

    #[tokio::test]
    async fn serial_route_keeps_tool_schemas_cached_and_blocks_at_dispatch() {
        use myriad_tools::registry::{Tool, ToolResult, ToolSpec};
        use serde_json::{Value, json};
        struct DummySwarm;
        #[async_trait]
        impl Tool for DummySwarm {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "Swarm".into(),
                    description: "fixture".into(),
                    input_schema: json!({}),
                }
            }
            async fn run(&self, _: &ToolContext, _: Value) -> ToolResult {
                panic!("Swarm must be blocked at dispatch during serial route");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let nested = dir.path().join("crates/sub");
        std::fs::create_dir_all(&nested).unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "test",
            vec![
                tool_round("s1", "Swarm", r#"{"action":"spawn"}"#),
                text_round("done"),
            ],
        ));
        let mut orch = orchestrator_with(provider.clone(), &nested, Guardrails::default())
            .with_enabled(false);
        assert!(orch.agent().git_workspace());
        orch.agent_mut().tools_mut().push(Box::new(DummySwarm));
        let mut swarm_error = None;
        let out = orch
            .run_goal("/route solo check this", |event| {
                if let AgentEvent::ToolCallFinished { name, result, .. } = event
                    && name == "Swarm"
                {
                    swarm_error = Some(result);
                }
            })
            .await
            .unwrap();
        assert_eq!(out.text, "done");
        let requests = provider.requests.lock().unwrap();
        assert!(
            requests[0].tools.iter().any(|t| t.name == "Swarm"),
            "Swarm schema must remain in request.tools to preserve prompt caching"
        );
        let err = swarm_error.expect("Swarm tool call should produce a dispatch error");
        assert!(err.is_error && err.content.contains("serial"), "{err:?}");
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
    fn clamp_is_pure_catalog_exact_match_only() {
        // Advertised future level kept verbatim.
        let mut spec = ModelSpec::new("m").with_effort(Some("ultra".into()));
        spec.validate_effort(Some(&["low".into(), "ultra".into(), "max".into()]));
        assert_eq!(spec.reasoning_effort.as_deref(), Some("ultra"));
        // Nonsense tokens are opaque labels: exact match kept, no semantics.
        let mut spec = ModelSpec::new("m").with_effort(Some("agron".into()));
        spec.validate_effort(Some(&["hydrogen".into(), "agron".into(), "carbon".into()]));
        assert_eq!(spec.reasoning_effort.as_deref(), Some("agron"));
        // Anything not advertised is recorded as nothing (auto/default).
        for (want, ladder) in [
            ("mega", vec!["low", "high"]),
            ("max", vec!["low", "medium", "high"]),
            ("high", vec!["hydrogen", "agron", "carbon"]),
            ("5", vec!["1", "2", "3"]),
        ] {
            let mut spec = ModelSpec::new("m").with_effort(Some(want.into()));
            let levels: Vec<String> = ladder.iter().map(|s| s.to_string()).collect();
            spec.validate_effort(Some(&levels));
            assert_eq!(
                spec.reasoning_effort, None,
                "{want} must not be recorded for {ladder:?}"
            );
        }
        // Numeric exact match kept.
        let mut spec = ModelSpec::new("m").with_effort(Some("2".into()));
        spec.validate_effort(Some(&["1".into(), "2".into(), "3".into()]));
        assert_eq!(spec.reasoning_effort.as_deref(), Some("2"));
        // Listed model with empty ladder (no reasoning support): effort is dropped.
        let mut spec = ModelSpec::new("m").with_effort(Some("high".into()));
        spec.validate_effort(Some(&[]));
        assert_eq!(spec.reasoning_effort, None);
        // Unlisted model / missing catalog: normalized selection is retained.
        let mut spec = ModelSpec::new("m").with_effort(Some(" HIGH ".into()));
        spec.validate_effort(None);
        assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn parses_model_specs_with_provider_and_effort() {
        let a = ModelSpec::parse("deepseek-reasoner")
            .unwrap()
            .with_effort(Some("high".into()));
        assert_eq!(a.provider, None);
        assert_eq!(a.model, "deepseek-reasoner");
        assert_eq!(a.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(a.to_string(), "deepseek-reasoner");

        let b = ModelSpec::parse("opencode-go/claude-sonnet-4-5").unwrap();
        assert_eq!(b.provider.as_deref(), Some("opencode-go"));
        assert_eq!(b.model, "claude-sonnet-4-5");
        assert_eq!(b.reasoning_effort, None);

        // A colon is part of the model id, never an effort separator.
        let alias = ModelSpec::parse("grok-4.7:xhigh").unwrap();
        assert_eq!(alias.model, "grok-4.7:xhigh");
        assert_eq!(alias.reasoning_effort, None);

        // An unsupported level drops to provider default.
        let mut clamped = ModelSpec::new("gpt-6-luna").with_effort(Some("max".into()));
        clamped.validate_effort(Some(&["low".into(), "medium".into(), "high".into()]));
        assert_eq!(
            clamped.reasoning_effort, None,
            "unadvertised name -> provider default"
        );
        let mut kept = ModelSpec::new("gpt-6-luna").with_effort(Some("max".into()));
        kept.validate_effort(Some(&["high".into(), "max".into()]));
        assert_eq!(kept.reasoning_effort.as_deref(), Some("max"));
        // Listed non-reasoning model drops effort; unlisted model retains it.
        let mut non_reasoning = ModelSpec::new("plain-chat").with_effort(Some("high".into()));
        non_reasoning.validate_effort(Some(&[]));
        assert_eq!(non_reasoning.reasoning_effort, None);
        let mut unlisted = ModelSpec::new("custom-chat").with_effort(Some("high".into()));
        unlisted.validate_effort(None);
        assert_eq!(unlisted.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn saved_orch_config_roundtrips_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestrator.json");
        let cfg = SavedOrchConfig {
            enabled: true,
            planner: Some(
                ModelSpec::parse("deepseek/deepseek-reasoner")
                    .unwrap()
                    .with_effort(Some("high".into())),
            ),
            executor: Some(
                ModelSpec::parse("opencode-go/deepseek-v4.1-flash")
                    .unwrap()
                    .with_effort(Some("low".into())),
            ),
            model: Some(
                ModelSpec::parse("anthropic/claude-sonnet-4")
                    .unwrap()
                    .with_effort(Some("medium".into())),
            ),
        };
        cfg.save(&path).unwrap();
        assert_eq!(SavedOrchConfig::load(&path), cfg);

        // Explicit Auto (`reasoning_effort: None`) roundtrips as `None`.
        let auto_cfg = SavedOrchConfig {
            enabled: false,
            planner: None,
            executor: None,
            model: Some(ModelSpec::parse("openai/gpt-5").unwrap().with_effort(None)),
        };
        auto_cfg.save(&path).unwrap();
        let loaded = SavedOrchConfig::load(&path);
        assert_eq!(loaded, auto_cfg);
        assert_eq!(
            loaded
                .model
                .as_ref()
                .and_then(|m| m.reasoning_effort.as_deref()),
            None
        );

        // Backward compatibility: older files without `model` parse cleanly.
        std::fs::write(&path, r#"{"enabled":false,"planner":null,"executor":null}"#).unwrap();
        assert_eq!(SavedOrchConfig::load(&path), SavedOrchConfig::default());
    }

    #[tokio::test]
    async fn disabled_orchestrator_acts_as_normal_agent_and_blocks_control_tools_at_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "normal",
            vec![
                tool_round("e1", EXIT_PLAN_MODE, r#"{"plan":"nope"}"#),
                text_round("ok"),
            ],
        ));
        let agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("normal-model"),
        );
        let mut orchestrator = Orchestrator::new(agent, Guardrails::default()).with_enabled(false);
        assert!(!orchestrator.plan_mode_flag().load(Ordering::SeqCst));
        orchestrator.turn("hello", |_| {}).await.unwrap();
        let history = orchestrator.agent().history();
        let err = history
            .iter()
            .find_map(|m| {
                m.content.iter().find_map(|b| match b {
                    myriad_wire::ContentBlock::ToolResult(r) => Some(r),
                    _ => None,
                })
            })
            .expect("control tool result");
        assert!(err.is_error && err.content.contains("disabled"), "{err:?}");
        assert_eq!(orchestrator.agent().cache_diagnostics().tools_breaks, 0);
    }

    #[tokio::test]
    async fn disabled_orchestrator_supports_plan_read_only_without_model_swap_or_schema_churn() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "single",
            vec![
                tool_round("w1", "Write", r#"{"path":"nope.txt","content":"x"}"#),
                text_round("planned"),
            ],
        ));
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
        assert!(!dir.path().join("nope.txt").exists());
        let req = provider.requests.lock().unwrap().pop().unwrap();
        assert_eq!(req.system.as_deref(), Some("Custom Agent Prompt"));
        let tail = format!("{:?}", req.messages.last().unwrap());
        assert!(tail.contains("<plan_mode>"), "{tail}");
        assert_eq!(orchestrator.agent().cache_diagnostics().tools_breaks, 0);
        assert_eq!(orchestrator.agent().cache_diagnostics().system_breaks, 0);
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

        orch.set_active_slot(
            ModelSlot::new(p_alt.clone(), "m-single").with_effort(Some("high".into())),
        );
        assert_eq!(orch.agent().model(), "m-single");
        assert_eq!(live.read().unwrap().model, "m-single");
        assert_eq!(
            live.read().unwrap().reasoning_effort.as_deref(),
            Some("high")
        );

        orch.set_enabled(true);
        orch.set_planner(ModelSlot::new(p_init.clone(), "planner-a"));
        orch.set_executor(ModelSlot::new(p_init.clone(), "exec-a"));
        orch.set_mode(Mode::Plan);
        assert_eq!(live.read().unwrap().model, "planner-a");

        orch.set_active_slot(
            ModelSlot::new(p_alt.clone(), "planner-b").with_effort(Some("medium".into())),
        );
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
        orch.turn("stop and check tests instead", |_| {})
            .await
            .unwrap();
        let last_text = |reqs: &[ChatRequest]| -> String {
            reqs.last()
                .and_then(|r| r.messages.last())
                .map(|m| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            myriad_wire::ContentBlock::Text(t) => Some(t.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        };
        {
            let reqs = planner_prov.requests.lock().unwrap();
            let tail = last_text(&reqs);
            assert!(tail.contains("reason=\"user_interrupt\""), "{tail}");
        }

        // Subsequent turn clears the consumed user_interrupt review
        orch.begin_user_turn();
        orch.turn("next question", |_| {}).await.unwrap();
        {
            let reqs = planner_prov.requests.lock().unwrap();
            let tail = last_text(&reqs);
            assert!(!tail.contains("<plan_review"), "{tail}");
        }
    }

    #[tokio::test]
    async fn free_mode_limit_exits_free_mode_into_plan() {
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
        assert_eq!(orchestrator.mode(), Mode::Execute);
        orchestrator.set_free_mode(true);
        assert!(orchestrator.is_free_mode());
        assert!(!orchestrator.plan_mode_flag().load(Ordering::SeqCst));
        orchestrator.last_plan = Some("stale plan".into());

        let error = orchestrator
            .turn("run failing tools", |_| {})
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            OrchestratorError::FailureLimit { failures: 2, .. }
        ));
        // The error text claims a return to plan mode: it must be real.
        assert!(!orchestrator.is_free_mode());
        assert!(!orchestrator.free_mode_flag().load(Ordering::SeqCst));
        assert_eq!(orchestrator.mode(), Mode::Plan);
        assert!(orchestrator.plan_mode_flag().load(Ordering::SeqCst));
        assert_eq!(orchestrator.last_plan(), None);
    }

    #[tokio::test]
    async fn free_mode_guardrails_survive_begin_user_turn() {
        // Real drivers call `begin_user_turn` before every turn, which parks
        // the mode at Plan. Free-mode guardrails must still bind there.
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
        orchestrator.set_free_mode(true);
        orchestrator.begin_user_turn();
        assert_eq!(orchestrator.mode(), Mode::Execute);

        let error = orchestrator
            .turn("run failing tools", |_| {})
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            OrchestratorError::FailureLimit { failures: 2, .. }
        ));
        assert!(!orchestrator.is_free_mode());
        assert_eq!(orchestrator.mode(), Mode::Plan);
    }

    #[tokio::test]
    async fn denied_handoff_does_not_switch_mode() {
        // In Execute the exit-plan tool is denylisted; its error result must
        // not be adopted as a plan or reset the step budget.
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                vec![tool_round("h1", EXIT_PLAN_MODE, "{}"), text_round("done")]
                    .into_iter()
                    .flatten()
                    .collect(),
            ],
        ));
        let mut orchestrator = orchestrator_with(provider, dir.path(), Guardrails::default());
        orchestrator.set_mode(Mode::Execute);
        orchestrator.steps = 7;

        orchestrator.turn("try to re-plan", |_| {}).await.unwrap();
        assert_eq!(orchestrator.mode(), Mode::Execute);
        assert_eq!(orchestrator.take_last_handoff(), None);
        assert_eq!(orchestrator.last_plan(), None);
        assert_eq!(orchestrator.steps, 8);
    }

    #[test]
    fn toggling_free_mode_clears_stale_plan_review_state() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
        let mut orchestrator = orchestrator_with(provider, dir.path(), Guardrails::default());

        orchestrator.last_plan = Some("plan".into());
        orchestrator.pending_review_reason = Some("step_limit".into());
        orchestrator.pending_review_note = Some("note".into());
        orchestrator.set_free_mode(true);
        assert_eq!(orchestrator.last_plan(), None);
        assert_eq!(orchestrator.pending_review_reason, None);
        assert_eq!(orchestrator.pending_review_note, None);

        orchestrator.last_plan = Some("plan".into());
        orchestrator.pending_review_reason = Some("consecutive_failures".into());
        orchestrator.set_free_mode(false);
        assert_eq!(orchestrator.last_plan(), None);
        assert_eq!(orchestrator.pending_review_reason, None);
        assert_eq!(orchestrator.pending_review_note, None);
    }

    /// Provider whose second round hangs until the shared cancel signal fires,
    /// mirroring the agent-level interrupt harness.
    struct InterruptingAfterToolsProvider {
        round: std::sync::atomic::AtomicUsize,
        cancel: tokio::sync::watch::Sender<u64>,
    }

    #[async_trait]
    impl Provider for InterruptingAfterToolsProvider {
        fn name(&self) -> &str {
            "interrupting"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            let round = self.round.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if round == 0 {
                let events: Vec<StreamEvent> = [
                    tool_round("c1", "Bash", "{\"command\":\"exit 1\"}"),
                    tool_round("c2", "Bash", "{\"command\":\"exit 1\"}"),
                ]
                .into_iter()
                .flatten()
                .collect();
                return Ok(Box::pin(futures_util::stream::iter(
                    events.into_iter().map(Ok),
                )));
            }
            let head: Vec<WireResult<StreamEvent>> = vec![Ok(StreamEvent::TextDelta {
                text: "partial".into(),
            })];
            let cancel = self.cancel.clone();
            let tail = futures_util::stream::poll_fn(move |_| {
                let next = cancel.borrow().wrapping_add(1);
                let _ = cancel.send(next);
                std::task::Poll::Pending
            });
            Ok(Box::pin(futures_util::stream::iter(head).chain(tail)))
        }
    }

    #[tokio::test]
    async fn interrupted_turn_does_not_count_toward_failure_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(0u64);
        let provider = Arc::new(InterruptingAfterToolsProvider {
            round: std::sync::atomic::AtomicUsize::new(0),
            cancel: cancel_tx,
        });
        let mut orchestrator = orchestrator_with(provider, dir.path(), Guardrails::default());
        orchestrator.agent_mut().set_cancel(Some(cancel_rx));
        assert_eq!(orchestrator.mode(), Mode::Execute);

        // Two failing tools would normally trip the limit, but the turn ends
        // in a user interrupt, so it must surface as an interrupted outcome.
        let outcome = orchestrator.turn("go", |_| {}).await.unwrap();
        assert!(is_interrupted_outcome(&outcome), "{outcome:?}");
        assert_eq!(orchestrator.consecutive_failures(), 0);
        assert_eq!(orchestrator.mode(), Mode::Execute);
    }

    #[test]
    fn switching_slots_does_not_wipe_new_effort_with_stale_ladder() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("p", vec![]));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default());

        // Simulate Turn 1 installing model A's ladder (`low`/`high`).
        orch.set_active_slot(
            ModelSlot::new(provider.clone(), "model-a").with_effort(Some("high".into())),
        );
        orch.agent_mut()
            .set_effort_levels(Some(vec!["low".into(), "high".into()]));
        assert_eq!(orch.agent().reasoning_effort(), Some("high"));

        // Switch to model B (`xhigh` not in model A's ladder) -> must keep `xhigh`.
        orch.set_active_slot(
            ModelSlot::new(provider.clone(), "model-b")
                .with_effort(Some("xhigh".into()))
                .with_provider_name(Some("opencode-go".into())),
        );
        assert_eq!(orch.agent().model(), "model-b");
        assert_eq!(orch.agent().reasoning_effort(), Some("xhigh"));

        // Same for dual-model Plan <-> Execute handoffs.
        orch.set_enabled(true);
        orch.set_planner(
            ModelSlot::new(provider.clone(), "model-a").with_effort(Some("low".into())),
        );
        orch.set_executor(
            ModelSlot::new(provider.clone(), "model-b").with_effort(Some("xhigh".into())),
        );
        orch.set_mode(Mode::Plan);
        orch.agent_mut()
            .set_effort_levels(Some(vec!["low".into(), "high".into()]));
        orch.set_mode(Mode::Execute);
        assert_eq!(orch.agent().model(), "model-b");
        assert_eq!(orch.agent().reasoning_effort(), Some("xhigh"));
    }

    #[test]
    fn provider_switch_and_catalog_refresh_update_delegated_effort() {
        let dir = tempfile::tempdir().unwrap();
        let a = Arc::new(ScriptedProvider::new("a", vec![]));
        let b = Arc::new(ScriptedProvider::new("b", vec![]));
        let mut orch = orchestrator_with(a.clone(), dir.path(), Guardrails::default());
        orch.set_active_slot(ModelSlot::new(a, "same").with_effort(Some("low".into())));
        orch.refresh_active_capabilities(&[ModelInfo::new("same").with_reasoning_efforts(["low"])]);
        orch.set_active_slot(ModelSlot::new(b, "same").with_effort(Some("high".into())));
        assert_eq!(orch.agent().reasoning_effort(), Some("high"));
        let mut info = ModelInfo::new("same").with_reasoning_efforts(["max"]);
        info.context_limit = Some(4096);
        orch.refresh_active_capabilities(&[info]);
        assert_eq!(orch.agent().reasoning_effort(), None);
        assert_eq!(orch.active_slot().read().unwrap().reasoning_effort, None);
        assert_eq!(orch.executor_slot().reasoning_effort, None);
        assert_eq!(orch.executor_slot().context_limit, Some(4096));
    }

    #[test]
    fn free_mode_in_single_mode_preserves_active_slot() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("p", vec![]));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default())
            .with_enabled(false);
        orch.set_active_slot(
            ModelSlot::new(provider, "custom-m")
                .with_effort(Some("xhigh".into()))
                .with_provider_name(Some("custom-p".into())),
        );
        orch.set_free_mode(true);
        assert_eq!(orch.agent().model(), "custom-m");
        assert_eq!(orch.agent().reasoning_effort(), Some("xhigh"));
        assert_eq!(
            orch.active_slot().read().unwrap().provider_name.as_deref(),
            Some("custom-p")
        );
    }

    #[test]
    fn adaptive_routing_keeps_user_selected_model_and_restores_roles() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("p", vec![]));
        let mut orch = orchestrator_with(provider.clone(), dir.path(), Guardrails::default())
            .with_roles(
                ModelSlot::new(provider.clone(), "stale-planner"),
                ModelSlot::new(provider.clone(), "stale-executor"),
            )
            .with_enabled(false);
        orch.set_active_slot(
            ModelSlot::new(provider, "user-chosen-model").with_effort(Some("high".into())),
        );

        orch.begin_goal("重构跨模块接口");
        assert!(orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Plan);
        assert_eq!(orch.agent().model(), "user-chosen-model");
        assert_eq!(orch.agent().reasoning_effort(), Some("high"));

        orch.set_mode(Mode::Execute);
        assert_eq!(orch.agent().model(), "user-chosen-model");

        orch.finish_user_turn();
        assert!(!orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Execute);
        assert_eq!(orch.agent().model(), "user-chosen-model");
        assert_eq!(orch.planner_slot().model, "stale-planner");
        assert_eq!(orch.executor_slot().model, "stale-executor");

        orch.begin_goal("重构跨模块接口");
        assert!(orch.is_enabled());
        orch.on_user_interrupt();
        assert!(!orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Execute);
        assert_eq!(orch.agent().model(), "user-chosen-model");
        assert_eq!(orch.planner_slot().model, "stale-planner");
        assert_eq!(orch.executor_slot().model, "stale-executor");
    }

    #[test]
    fn adaptive_false_skips_auto_plan_and_budget_spec_applies() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("p", vec![]));
        let spec = myriad_tools::budget::BudgetSpec {
            max_workers: Some(1),
            max_subagents: Some(1),
            max_tool_calls: Some(2),
            max_tokens: Some(100),
            max_seconds: Some(30),
        };
        let mut orch = orchestrator_with(provider, dir.path(), Guardrails::default())
            .with_enabled(false)
            .with_adaptive(false)
            .with_budget_spec(spec);

        orch.begin_goal("重构跨模块接口");
        assert!(!orch.is_enabled());
        assert_eq!(orch.mode(), Mode::Execute);
        assert!(orch.agent.route.is_none());

        let budget = orch.agent().budget();
        assert!(budget.deadline.is_some());
        let p = budget.worker().unwrap();
        assert!(budget.worker().is_err());
        drop(p);
        assert!(budget.reserve_calls(2));
        assert!(!budget.reserve_calls(1));
    }
}
