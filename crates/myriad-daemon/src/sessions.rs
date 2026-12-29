//! Live resident sessions inside `myriadd` with pub/sub TurnEvent streaming.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use myriad_core::agent::{Agent, AgentEvent, AgentOptions};
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::orchestrator::{
    Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, OrchestratorError, SavedOrchConfig,
};
use myriad_core::prompt::{SystemPrompt, discover_primary_agents, discover_project_rules};
use myriad_core::session::SessionStore;
use myriad_core::session_builder::{
    attach_configured_extensions, build_tool_context, render_system_prompt,
};
use myriad_core::stream::{TurnEvent, stop_reason_label};
use myriad_core::subagent::{
    BackgroundEventNotifier, BackgroundNotifier, BackgroundSubagentEvent,
    BackgroundSubagentNotification, SubagentModelResolver, SubagentTool,
};
use myriad_swarm::{
    SwarmMode, SwarmMonitor, SwarmSnapshot, SwarmTool, WorkerModelResolver, build_swarm_directive,
};
#[cfg(test)]
use myriad_tools::ToolContext;
use myriad_tools::ToolRegistry;
#[cfg(test)]
use myriad_wire::validate_reasoning_effort;
use myriad_wire::{Provider, StopReason, normalize_reasoning_effort};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc, watch};

const MAX_BUFFERED_EVENTS: usize = 4000;

/// Compare two workspace paths: canonicalized when possible, lexical
/// absolute-path normalization as fallback.
pub(crate) fn paths_same(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    lexical_absolute(a) == lexical_absolute(b)
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir => out.push(component.as_os_str()),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Persisted specs whose slot resolution failed at load time; syncing the
/// default-fallback slot would overwrite them, so they are re-restored
/// after every `sync_session_meta`.
#[derive(Debug, Clone, Default)]
pub struct UnresolvedSpecs {
    pub planner: Option<ModelSpec>,
    pub executor: Option<ModelSpec>,
    pub model: Option<ModelSpec>,
}

/// One active resident session hosted by `myriadd`.
pub struct LiveSession {
    pub session_id: String,
    store: SessionStore,
    pub workspace: PathBuf,
    pub config: Config,
    pub provider_config: ProviderConfig,
    pub orchestrator: Arc<Mutex<Orchestrator>>,
    pub swarm_monitor: Arc<StdMutex<Option<SwarmMonitor>>>,
    pub cancel_tx: watch::Sender<u64>,
    pub busy: Arc<AtomicBool>,
    pub events: Arc<StdMutex<std::collections::VecDeque<(u64, TurnEvent)>>>,
    pub next_seq: Arc<AtomicU64>,
    pub unresolved: Arc<StdMutex<UnresolvedSpecs>>,
    pub tx: broadcast::Sender<(usize, TurnEvent)>,
}

impl LiveSession {
    // A local client may have reverted or forked the persisted conversation
    // since our last turn. Keep the resident tools, not a stale branch.
    fn refresh_session(&self, orch: &mut Orchestrator) -> anyhow::Result<()> {
        let tree = self
            .store
            .open_for_workspace(&self.session_id, Some(&self.workspace))?;
        let cached = orch.agent().session();
        if cached.cursor() != tree.cursor() || cached.len() != tree.len() {
            orch.replace_session(tree);
        } else if cached.meta() != tree.meta()
            || tree.saved_compaction() != orch.agent().compaction()
        {
            orch.agent_mut().replace_session(tree);
        }
        Ok(())
    }

    fn emit(&self, event: TurnEvent) {
        let mut buf = self.events.lock().unwrap();
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        buf.push_back((seq, event.clone()));
        if buf.len() > MAX_BUFFERED_EVENTS {
            buf.pop_front();
        }
        let _ = self.tx.send((seq as usize, event));
    }

    /// Sync meta, then restore any slot specs that failed to resolve at
    /// load time so a default-fallback slot never overwrites them.
    fn sync_preserving_unresolved(
        &self,
        orch: &mut Orchestrator,
        agent_name: Option<&str>,
        swarm_active: Option<bool>,
    ) -> anyhow::Result<()> {
        let unresolved = self.unresolved.lock().unwrap().clone();
        orch.sync_session_meta(agent_name, swarm_active)?;
        if unresolved.planner.is_none()
            && unresolved.executor.is_none()
            && unresolved.model.is_none()
        {
            return Ok(());
        }
        let planner = unresolved.planner.clone();
        let executor = unresolved.executor.clone();
        let model = unresolved.model.clone();
        orch.agent_mut().session_mut().update_meta(|meta| {
            if let Some(spec) = planner {
                meta.planner = Some(spec);
            }
            if let Some(spec) = executor {
                meta.executor = Some(spec);
            }
            if let Some(spec) = model {
                meta.model = Some(spec);
            }
        })?;
        Ok(())
    }
}

/// Manages resident live sessions across workspaces.
pub struct SessionManager {
    store: SessionStore,
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    /// Per-session turn guards shared between the live-turn path
    /// (`session.turn.start`) and the one-shot `agent.turn` RPC, which
    /// builds its own orchestrator and would otherwise write the same
    /// session JSONL concurrently with a live turn.
    turn_guards: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SessionManager {
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            sessions: Mutex::new(HashMap::new()),
            turn_guards: Mutex::new(HashMap::new()),
        }
    }

    async fn turn_guard_arc(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guards = self.turn_guards.lock().await;
        Arc::clone(
            guards
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Acquire the per-session turn guard without waiting. Returns `None`
    /// when a turn is already running for this session on either path.
    pub async fn try_turn_guard(
        &self,
        session_id: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        if let Some(live) = self.get(session_id).await
            && live.busy.load(Ordering::SeqCst)
        {
            return None;
        }
        self.turn_guard_arc(session_id).await.try_lock_owned().ok()
    }

    pub async fn get(&self, session_id: &str) -> Option<Arc<LiveSession>> {
        self.sessions.lock().await.get(session_id).cloned()
    }

    pub async fn evict(&self, session_id: &str) {
        self.sessions.lock().await.remove(session_id);
    }

    pub async fn get_or_load(
        &self,
        workspace: &Path,
        session_id: &str,
    ) -> anyhow::Result<Arc<LiveSession>> {
        if let Some(existing) = self.sessions.lock().await.get(session_id).cloned() {
            if !paths_same(&existing.workspace, workspace) {
                anyhow::bail!(
                    "workspace mismatch: session `{session_id}` belongs to a different workspace"
                );
            }
            return Ok(existing);
        }

        let guard = self.turn_guard_arc(session_id).await;
        let live = build_live_session(&self.store, workspace, session_id, guard).await?;
        let mut map = self.sessions.lock().await;
        if let Some(existing) = map.get(session_id).cloned() {
            if !paths_same(&existing.workspace, workspace) {
                anyhow::bail!(
                    "workspace mismatch: session `{session_id}` belongs to a different workspace"
                );
            }
            return Ok(existing);
        }
        map.insert(session_id.to_string(), Arc::clone(&live));
        Ok(live)
    }

    pub async fn start_turn(
        &self,
        workspace: &Path,
        session_id: &str,
        message: String,
    ) -> anyhow::Result<usize> {
        let turn_guard = self
            .try_turn_guard(session_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("session `{session_id}` turn already in progress"))?;
        let live = self.get_or_load(workspace, session_id).await?;
        // Capture before publishing busy=true: a cancel issued immediately
        // after start_turn returns must not be mistaken for a later turn.
        let initial_cancel = *live.cancel_tx.borrow();
        if live
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            anyhow::bail!("session `{session_id}` turn already in progress");
        }

        let start_seq = live.next_seq.load(Ordering::SeqCst) as usize;
        let live_bg = Arc::clone(&live);
        tokio::spawn(async move {
            let _turn_guard = turn_guard;
            run_live_turn(live_bg, message, initial_cancel).await;
        });
        Ok(start_seq)
    }

    pub async fn cancel_turn(&self, session_id: &str) -> bool {
        let Some(live) = self.get(session_id).await else {
            return false;
        };
        if !live.busy.load(Ordering::SeqCst) {
            return false;
        }
        // send() discards the value before the spawned task subscribes.
        live.cancel_tx.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
        true
    }

    pub async fn poll_events(&self, session_id: &str, since: usize) -> Option<Value> {
        let live = self.get(session_id).await?;
        let (slice, next, gap) = {
            let buf = live.events.lock().unwrap();
            let since_u64 = since as u64;
            let slice: Vec<TurnEvent> = buf
                .iter()
                .filter(|(seq, _)| *seq >= since_u64)
                .map(|(_, ev)| ev.clone())
                .collect();
            (
                slice,
                live.next_seq.load(Ordering::SeqCst) as usize,
                buf.front().is_some_and(|(n, _)| *n > since_u64),
            )
        };
        let busy = live.busy.load(Ordering::SeqCst);
        let state_json = match live.orchestrator.try_lock() {
            Ok(orch) => {
                let model_provider = orch
                    .active_slot()
                    .read()
                    .ok()
                    .and_then(|s| s.provider_name.clone());
                json!({
                    "session_id": session_id,
                    "events": slice, "snapshot_required":gap,
                    "next": next,
                    "busy": busy,
                    "mode": orch.mode().to_string(),
                    "model": orch.agent().model(),
                    "model_provider": model_provider,
                    "model_effort": orch.agent().reasoning_effort(),
                    "orch_enabled": orch.is_enabled(),
                    "planner": orch.planner_slot().display_label(),
                    "planner_model": orch.planner_slot().model,
                    "planner_provider": orch.planner_slot().provider_name,
                    "planner_effort": orch.planner_slot().reasoning_effort,
                    "executor": orch.executor_slot().display_label(),
                    "executor_model": orch.executor_slot().model,
                    "executor_provider": orch.executor_slot().provider_name,
                    "executor_effort": orch.executor_slot().reasoning_effort,
                })
            }
            Err(_) => json!({
                "session_id": session_id,
                "events": slice, "snapshot_required":gap,
                "next": next,
                "busy": busy,
                "mode": "busy",
                "model": "",
                "model_provider": Value::Null,
                "model_effort": Value::Null,
                "orch_enabled": false,
                "planner": "",
                "planner_model": "",
                "planner_provider": Value::Null,
                "planner_effort": Value::Null,
                "executor": "",
                "executor_model": "",
                "executor_provider": Value::Null,
                "executor_effort": Value::Null,
            }),
        };
        Some(state_json)
    }

    pub async fn subscribe(
        &self,
        session_id: &str,
        since: usize,
        workspace: Option<&str>,
    ) -> Option<(
        Vec<(usize, TurnEvent)>,
        broadcast::Receiver<(usize, TurnEvent)>,
        bool,
    )> {
        let live = self.get(session_id).await?;
        if workspace.is_some_and(|ws| !paths_same(&live.workspace, Path::new(ws.trim()))) {
            return None;
        }
        let rx = live.tx.subscribe();
        let backlog = {
            let buf = live.events.lock().unwrap();
            let since_u64 = since as u64;
            buf.iter()
                .filter(|(seq, _)| *seq >= since_u64)
                .map(|(seq, ev)| (*seq as usize, ev.clone()))
                .collect::<Vec<_>>()
        };
        let busy = live.busy.load(Ordering::SeqCst);
        Some((backlog, rx, busy))
    }

    pub async fn continue_subagent(
        &self,
        workspace: &Path,
        session_id: &str,
        child: &str,
        task: &str,
    ) -> anyhow::Result<()> {
        let live = self.get_or_load(workspace, session_id).await?;
        let mut orch = live
            .orchestrator
            .try_lock()
            .map_err(|_| anyhow::anyhow!("session turn in progress"))?;
        live.refresh_session(&mut orch)?;
        let result = orch.agent().continue_subagent(child, task).await;
        anyhow::ensure!(!result.is_error, "{}", result.content);
        Ok(())
    }

    pub async fn configure_orch(
        &self,
        workspace: &Path,
        session_id: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        let live = self.get_or_load(workspace, session_id).await?;
        self.apply_config_to_live(&live, workspace, session_id, params)
            .await
    }

    /// Apply session configuration to an already-resident [`LiveSession`],
    /// returning `Ok(None)` when the session is not currently loaded in memory.
    pub async fn apply_config_if_loaded(
        &self,
        workspace: &Path,
        session_id: &str,
        params: &Value,
    ) -> anyhow::Result<Option<myriad_core::session::SessionSummary>> {
        let Some(live) = self.get(session_id).await else {
            return Ok(None);
        };
        anyhow::ensure!(
            paths_same(workspace, &live.workspace),
            "workspace mismatch: session `{session_id}` belongs to a different workspace"
        );
        self.apply_config_to_live(&live, workspace, session_id, params)
            .await?;
        let orch = live
            .orchestrator
            .try_lock()
            .map_err(|_| anyhow::anyhow!("session turn in progress"))?;
        Ok(Some(orch.agent().session().summary()))
    }

    async fn apply_config_to_live(
        &self,
        live: &Arc<LiveSession>,
        workspace: &Path,
        session_id: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        let mut orch = live
            .orchestrator
            .try_lock()
            .map_err(|_| anyhow::anyhow!("session turn in progress"))?;
        live.refresh_session(&mut orch)?;
        let resilience = live.config.limits.resilience();

        // Prepare phase: parse and resolve EVERYTHING fallible up front.
        // The previous code mutated `orch` field-by-field and bailed
        // mid-way (unknown mode/agent/provider), leaving a half-applied
        // config in memory that the next successful sync would persist —
        // despite the old comment claiming nothing changed on error.
        let planner_spec = validated_spec(params, "planner")?;
        let executor_spec = validated_spec(params, "executor")?;
        let model_spec = validated_spec(params, "model")?;
        let enabled = params
            .get("enabled")
            .or_else(|| params.get("orch_enabled"))
            .and_then(Value::as_bool);
        let mode_param = params.get("mode").and_then(Value::as_str);
        if let Some(mode) = mode_param
            && !matches!(mode, "plan" | "execute")
        {
            anyhow::bail!("unknown mode `{mode}`");
        }
        let planner_slot = match &planner_spec {
            Some(spec) => Some(resolve_slot(
                &live.config,
                &live.provider_config,
                &resilience,
                spec,
            )?),
            None => None,
        };
        let executor_slot = match &executor_spec {
            Some(spec) => Some(resolve_slot(
                &live.config,
                &live.provider_config,
                &resilience,
                spec,
            )?),
            None => None,
        };
        let model_slot = match &model_spec {
            Some(spec) => Some(resolve_slot(
                &live.config,
                &live.provider_config,
                &resilience,
                spec,
            )?),
            None => None,
        };
        let mut agent_name = orch.agent().session().meta().agent.clone();
        let agent_system = if let Some(req_agent) = params.get("agent").and_then(Value::as_str) {
            let agents = discover_primary_agents(workspace);
            let def = agents
                .into_iter()
                .find(|a| a.name.eq_ignore_ascii_case(req_agent))
                .ok_or_else(|| anyhow::anyhow!("unknown agent `{req_agent}`"))?;
            let mut sys = SystemPrompt::new().base(&def.prompt);
            if let Some(rules) = discover_project_rules(workspace) {
                sys = sys.project_rules(rules);
            }
            sys = sys.dynamic(format!("Workspace: {}", workspace.display()));
            agent_name = Some(def.name);
            Some(sys.render())
        } else {
            None
        };
        let swarm_active = params.get("swarm_active").and_then(Value::as_bool);

        // Apply phase: everything below is infallible by construction.
        if let Some(enabled) = enabled {
            orch.set_enabled(enabled);
            if enabled {
                orch.set_mode(Mode::Plan);
            }
        }
        match mode_param {
            Some("plan") => orch.set_mode(Mode::Plan),
            Some("execute") => {
                if orch.is_enabled() {
                    orch.approve_plan();
                } else {
                    orch.set_mode(Mode::Execute);
                }
            }
            _ => {}
        }
        if let Some(slot) = planner_slot {
            orch.set_planner(slot);
            live.unresolved.lock().unwrap().planner = None;
        }
        if let Some(slot) = executor_slot {
            orch.set_executor(slot);
            live.unresolved.lock().unwrap().executor = None;
        }
        if let Some(slot) = model_slot {
            orch.set_active_slot(slot);
            live.unresolved.lock().unwrap().model = None;
        }
        if let Some(system) = agent_system {
            orch.agent_mut().set_system(system);
        }
        apply_catalog_limits_for_active_slot(&mut orch, &live.config, &live.provider_config);
        live.sync_preserving_unresolved(&mut orch, agent_name.as_deref(), swarm_active)?;
        let model_provider = orch
            .active_slot()
            .read()
            .ok()
            .and_then(|s| s.provider_name.clone());
        Ok(json!({
            "ok": true,
            "session_id": session_id,
            "orch_enabled": orch.is_enabled(),
            "mode": orch.mode().to_string(),
            "model": orch.agent().model(),
            "model_provider": model_provider,
            "model_effort": orch.agent().reasoning_effort(),
            "planner": orch.planner_slot().display_label(),
            "planner_model": orch.planner_slot().model,
            "planner_provider": orch.planner_slot().provider_name,
            "planner_effort": orch.planner_slot().reasoning_effort,
            "executor": orch.executor_slot().display_label(),
            "executor_model": orch.executor_slot().model,
            "executor_provider": orch.executor_slot().provider_name,
            "executor_effort": orch.executor_slot().reasoning_effort,
            "agent": agent_name.unwrap_or_else(|| "build".into()),
        }))
    }

    pub async fn swarm_snapshot(&self, session_id: &str) -> Option<SwarmSnapshot> {
        let live = self.get(session_id).await?;
        let mon = live.swarm_monitor.lock().ok()?.clone()?;
        Some(mon.snapshot())
    }

    pub async fn swarm_action(
        &self,
        session_id: &str,
        task_id: &str,
        action: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        let live = self
            .get(session_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("session `{session_id}` is not active"))?;
        let mon = live
            .swarm_monitor
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| anyhow::anyhow!("swarm monitor unavailable for `{session_id}`"))?;
        if !mon.contains_worker(task_id) {
            anyhow::bail!("unknown worker `{task_id}`");
        }
        match action {
            "steer" => {
                let instruction = params
                    .get("instruction")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("`instruction` is required"))?;
                Ok(json!({ "delivered": mon.steer(task_id, instruction) }))
            }
            "pause" => Ok(json!({ "paused": mon.pause(task_id) })),
            "resume" => Ok(json!({ "resumed": mon.resume(task_id) })),
            "model" | "set_model" => {
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("`model` is required"))?;
                Ok(json!({ "updated": mon.set_model(task_id, model) }))
            }
            "kill" => Ok(json!({ "killed": mon.kill(task_id) })),
            "verify" => {
                let target = params
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("main");
                let passed = mon.verify(task_id, target).await?;
                Ok(json!({ "passed": passed }))
            }
            other => anyhow::bail!("unknown swarm action `{other}`"),
        }
    }
}

async fn build_live_session(
    store: &SessionStore,
    workspace: &Path,
    session_id: &str,
    turn_guard: Arc<Mutex<()>>,
) -> anyhow::Result<Arc<LiveSession>> {
    let tree = store.open_for_workspace(session_id, Some(workspace))?;
    let meta = tree.meta().clone();
    let config = Config::load_default()?;
    let (pname, provider_config) = config.selected_provider_or_preset()?;
    let resilience = config.limits.resilience();
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let (provider, _, _) = provider_config.build_for_model(
        &model,
        &provider_config.cached_models(),
        resilience.clone(),
    )?;
    let provider: Arc<dyn Provider> = Arc::from(provider);

    let profile_dirs = vec![workspace.join("profiles")];
    let mut tools = ToolRegistry::core();
    for warn in attach_configured_extensions(&mut tools, &config, workspace).await {
        eprintln!("warn: {warn}");
    }

    let base_prompt = meta.agent.as_deref().and_then(|agent_name| {
        discover_primary_agents(workspace)
            .into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(agent_name))
            .map(|a| a.prompt)
    });
    let scratch_dir = if myriad_core::agent::is_ephemeral_workspace(workspace) {
        workspace.to_path_buf()
    } else {
        myriad_core::agent::scratch_root_for(tree.id())
    };
    let mut options = AgentOptions::new(&model);
    options.memory = config.memory;
    options.max_tool_rounds = config.agent.max_tool_rounds.filter(|&r| r > 0);
    options.cache_ttl = config.agent.normalized_cache_ttl();
    options.system = render_system_prompt(
        base_prompt.as_deref(),
        &config,
        workspace,
        meta.workspace.as_deref().map(Path::new),
        Some(&scratch_dir),
    );
    let ctx = build_tool_context(&config, workspace)?;
    let agent = Agent::new(Arc::clone(&provider), tools, ctx, options).with_session(tree);

    let mut orch = Orchestrator::new(agent, Guardrails::default())
        .with_enabled(meta.orch_enabled)
        .with_adaptive(config.routing.adaptive_enabled())
        .with_budget_spec(config.budget.to_spec())
        .with_provider_name(pname);
    if !meta.orch_enabled && meta.mode.as_deref() == Some("plan") {
        orch.set_mode(Mode::Plan);
    }
    let mut unresolved = UnresolvedSpecs::default();
    if let Some(spec) = meta.planner.as_ref() {
        match resolve_slot(&config, &provider_config, &resilience, spec) {
            Ok(slot) => orch.set_planner(slot),
            Err(error) => {
                eprintln!(
                    "warn: failed to resolve planner spec `{}` for session `{session_id}`: {error}",
                    spec.label()
                );
                unresolved.planner = Some(spec.clone());
            }
        }
    }
    if let Some(spec) = meta.executor.as_ref() {
        match resolve_slot(&config, &provider_config, &resilience, spec) {
            Ok(slot) => orch.set_executor(slot),
            Err(error) => {
                eprintln!(
                    "warn: failed to resolve executor spec `{}` for session `{session_id}`: {error}",
                    spec.label()
                );
                unresolved.executor = Some(spec.clone());
            }
        }
    }
    if !orch.is_enabled() {
        if let Some(spec) = meta.model.as_ref() {
            match resolve_slot(&config, &provider_config, &resilience, spec) {
                Ok(slot) => orch.set_active_slot(slot),
                Err(error) => {
                    eprintln!(
                        "warn: failed to resolve model spec `{}` for session `{session_id}`: {error}",
                        spec.label()
                    );
                    unresolved.model = Some(spec.clone());
                }
            }
        } else if let Some(spec) = SavedOrchConfig::load_default().model.as_ref()
            && let Ok(slot) = resolve_slot(&config, &provider_config, &resilience, spec)
        {
            orch.set_active_slot(slot);
        }
    }
    apply_catalog_limits_for_active_slot(&mut orch, &config, &provider_config);
    let (background_tx, background_rx) =
        mpsc::unbounded_channel::<BackgroundSubagentNotification>();
    let (background_event_tx, background_event_rx) =
        mpsc::unbounded_channel::<BackgroundSubagentEvent>();
    let background_notifier: BackgroundNotifier = Arc::new(move |notification| {
        let _ = background_tx.send(notification);
    });
    let background_event_notifier: BackgroundEventNotifier = Arc::new(move |event| {
        let _ = background_event_tx.send(event);
    });

    let r_cfg = config.clone();
    let r_pcfg = provider_config.clone();
    let r_res = resilience.clone();
    let subagent_resolver: SubagentModelResolver =
        Arc::new(move |spec: &ModelSpec| resolve_slot(&r_cfg, &r_pcfg, &r_res, spec));
    let subagent_tool = SubagentTool::new(Arc::clone(&provider), &model, profile_dirs.clone())
        .with_sessions(store.clone())
        .with_active_slot(orch.active_slot())
        .with_model_resolver(subagent_resolver)
        .with_plan_mode(orch.plan_mode_flag())
        .with_background_notifier(background_notifier.clone())
        .with_background_event_notifier(background_event_notifier.clone());
    orch.agent_mut()
        .tools_mut()
        .insert_or_replace(Box::new(subagent_tool));

    let r_cfg = config.clone();
    let r_pcfg = provider_config.clone();
    let r_res = resilience.clone();
    let resolver: WorkerModelResolver =
        Arc::new(move |spec: &ModelSpec| resolve_slot(&r_cfg, &r_pcfg, &r_res, spec));
    let swarm_verifier = myriad_swarm::Verifier::from_config(
        workspace,
        &config.verify.checks,
        config.verify.timeout_secs,
    );
    let swarm_tool = SwarmTool::new_with_verifier(
        workspace,
        provider,
        &model,
        profile_dirs,
        orch.plan_mode_flag(),
        swarm_verifier,
    )?
    .with_model_resolver(resolver)
    .with_active_slot(orch.active_slot());
    let swarm_monitor = swarm_tool.monitor();
    orch.agent_mut()
        .tools_mut()
        .insert_or_replace(Box::new(swarm_tool));

    let (cancel_tx, _) = watch::channel(0u64);
    let (tx, _) = broadcast::channel(512);
    let live = Arc::new(LiveSession {
        store: store.clone(),
        session_id: session_id.to_string(),
        workspace: workspace.to_path_buf(),
        config,
        provider_config,
        orchestrator: Arc::new(Mutex::new(orch)),
        swarm_monitor: Arc::new(StdMutex::new(Some(swarm_monitor))),
        cancel_tx,
        busy: Arc::new(AtomicBool::new(false)),
        events: Default::default(),
        next_seq: Arc::new(AtomicU64::new(0)),
        unresolved: Arc::new(StdMutex::new(unresolved)),
        tx,
    });
    tokio::spawn(live_background_worker(
        Arc::downgrade(&live),
        background_rx,
        turn_guard,
    ));
    tokio::spawn(live_background_event_worker(
        Arc::downgrade(&live),
        background_event_rx,
    ));
    Ok(live)
}

async fn live_background_worker(
    live: std::sync::Weak<LiveSession>,
    mut receiver: mpsc::UnboundedReceiver<BackgroundSubagentNotification>,
    turn_guard: Arc<Mutex<()>>,
) {
    while let Some(notification) = receiver.recv().await {
        let _guard = turn_guard.lock().await;
        let Some(live) = live.upgrade() else { break };
        if notification.parent_session != live.session_id {
            continue;
        }
        let initial_cancel = *live.cancel_tx.borrow();
        live.busy.store(true, Ordering::SeqCst);
        run_live_turn(live, notification.parent_prompt(), initial_cancel).await;
    }
}

async fn live_background_event_worker(
    live: std::sync::Weak<LiveSession>,
    mut receiver: mpsc::UnboundedReceiver<BackgroundSubagentEvent>,
) {
    while let Some(event) = receiver.recv().await {
        let Some(live) = live.upgrade() else { break };
        if event.parent_session != live.session_id {
            continue;
        }
        live.emit(TurnEvent::Subagent {
            id: event.subagent_id,
            role: event.role,
            event: Box::new(event.event),
        });
    }
}

/// Trim `model`/`provider` and normalize `reasoning_effort` (trim +
/// `normalize_reasoning_effort`) before persisting. Blank model is invalid.
pub(crate) fn normalize_spec(spec: ModelSpec, field: &str) -> anyhow::Result<ModelSpec> {
    let mut spec = spec;
    spec.model = spec.model.trim().to_string();
    anyhow::ensure!(
        !spec.model.is_empty(),
        "invalid model spec for `{field}`: model cannot be empty"
    );
    spec.provider = spec
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    spec.reasoning_effort = spec
        .reasoning_effort
        .as_deref()
        .and_then(normalize_reasoning_effort);
    Ok(spec)
}

/// Parse an optional model-spec field: absent/`null` => `None`; present but
/// unparseable (or blank model) => invalid-request error.
pub(crate) fn validated_spec(params: &Value, field: &str) -> anyhow::Result<Option<ModelSpec>> {
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(spec) = ModelSpec::from_json(value) else {
        anyhow::bail!("invalid model spec for `{field}`");
    };
    Ok(Some(normalize_spec(spec, field)?))
}

pub(crate) fn apply_catalog_limits_for_active_slot(
    orch: &mut Orchestrator,
    config: &Config,
    base_pcfg: &ProviderConfig,
) {
    config.apply_catalog(orch, Some(base_pcfg), &[]);
}

pub(crate) fn resolve_slot(
    config: &Config,
    base_pcfg: &ProviderConfig,
    resilience: &myriad_wire::resilience::Resilience,
    spec: &ModelSpec,
) -> anyhow::Result<ModelSlot> {
    config.resolve_slot(Some(base_pcfg), &[], resilience, spec)
}

async fn run_live_turn(live: Arc<LiveSession>, message: String, initial_cancel: u64) {
    let cancel_rx = live.cancel_tx.subscribe();
    let mut orch = live.orchestrator.lock().await;
    if let Err(error) = live.refresh_session(&mut orch) {
        live.emit(TurnEvent::Error {
            message: error.to_string(),
        });
        live.busy.store(false, Ordering::SeqCst);
        return;
    }
    // Cancelled before this task even started (generation captured in
    // `start_turn`): do not run the turn at all.
    if *cancel_rx.borrow() != initial_cancel {
        live.emit(TurnEvent::Done {
            stop_reason: "interrupted".into(),
            model: None,
            reasoning_effort: None,
        });
        live.busy.store(false, Ordering::SeqCst);
        return;
    }

    orch.begin_goal(&message);
    orch.agent_mut().set_cancel(Some(cancel_rx.clone()));
    live.emit(TurnEvent::Mode {
        mode: orch.mode().to_string(),
    });

    let trimmed = message.trim();
    let mut swarm_flag: Option<bool> = None;
    let mut is_plan_prefix = false;
    let mut current_prompt = if let Some(rest) = trimmed.strip_prefix("/swarm-audit") {
        swarm_flag = Some(true);
        let is_git = live.workspace.join(".git").exists();
        let in_plan = orch.is_enabled() && orch.mode() == Mode::Plan;
        build_swarm_directive(SwarmMode::Audit, rest.trim(), is_git, in_plan)
    } else if trimmed == "/swarm" || trimmed.starts_with("/swarm ") {
        swarm_flag = Some(true);
        let raw = trimmed.strip_prefix("/swarm").unwrap_or("").trim();
        let (mode, goal) = if let Some(rest) = raw.strip_prefix("audit")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            (SwarmMode::Audit, rest.trim())
        } else {
            (SwarmMode::General, raw)
        };
        let is_git = live.workspace.join(".git").exists();
        let in_plan = orch.is_enabled() && orch.mode() == Mode::Plan;
        build_swarm_directive(mode, goal, is_git, in_plan)
    } else {
        let goal = trimmed
            .strip_prefix("/plan ")
            .map(str::trim)
            .filter(|g| !g.is_empty());
        is_plan_prefix = goal.is_some();
        goal.unwrap_or(trimmed).to_string()
    };

    let mut result = Err(OrchestratorError::Agent(anyhow::anyhow!("not run")));
    let mut interrupted = false;

    for handoff_round in 0..=myriad_core::Orchestrator::MAX_HANDOFFS {
        apply_catalog_limits_for_active_slot(&mut orch, &live.config, &live.provider_config);
        let round_res = {
            let live_ref = Arc::clone(&live);
            let mut forward = move |event: AgentEvent| live_ref.emit(TurnEvent::from_agent(event));
            if is_plan_prefix {
                orch.plan(&current_prompt, &mut forward).await
            } else {
                orch.turn(&current_prompt, &mut forward).await
            }
        };
        result = round_res;
        // Cancel/interrupt wins over guardrail handling and handoffs: an
        // interrupted turn never auto-continues, whatever the outcome was.
        let cancel_changed = *cancel_rx.borrow() != initial_cancel;
        let outcome_interrupted = matches!(
            &result,
            Ok(outcome)
                if matches!(
                    &outcome.stop_reason,
                    StopReason::Other(reason) if reason == "interrupted"
                )
        );
        if cancel_changed || outcome_interrupted {
            orch.agent_mut().set_cancel(None);
            orch.on_user_interrupt();
            interrupted = true;
            break;
        }
        if let Some((mode, prompt)) = orch.continuation(handoff_round, result.as_ref().err()) {
            live.emit(TurnEvent::Mode {
                mode: mode.to_string(),
            });
            current_prompt = prompt.into();
            is_plan_prefix = false;
            continue;
        }
        break;
    }

    orch.agent_mut().set_cancel(None);
    if !interrupted {
        orch.finish_user_turn();
    }
    let agent_name = orch.agent().session().meta().agent.clone();
    if let Err(error) =
        live.sync_preserving_unresolved(&mut orch, agent_name.as_deref(), swarm_flag)
    {
        live.emit(TurnEvent::Error {
            message: format!("cannot persist session metadata: {error}"),
        });
    }

    let mode = orch.mode().to_string();
    if interrupted {
        live.emit(TurnEvent::Mode { mode });
        match result {
            Ok(outcome) => {
                live.emit(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                    cache_read_tokens: outcome.usage.cache_read_tokens,
                    cache_write_tokens: outcome.usage.cache_write_tokens,
                    reasoning_tokens: outcome.usage.reasoning_tokens,
                    elapsed_ms: outcome.elapsed_ms,
                });
                live.emit(TurnEvent::Done {
                    stop_reason: "interrupted".into(),
                    model: Some(outcome.model.clone()),
                    reasoning_effort: outcome.reasoning_effort.clone(),
                });
            }
            Err(error) => {
                live.emit(TurnEvent::Error {
                    message: error.to_string(),
                });
            }
        }
    } else {
        match result {
            Ok(outcome) => {
                live.emit(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                    cache_read_tokens: outcome.usage.cache_read_tokens,
                    cache_write_tokens: outcome.usage.cache_write_tokens,
                    reasoning_tokens: outcome.usage.reasoning_tokens,
                    elapsed_ms: outcome.elapsed_ms,
                });
                live.emit(TurnEvent::Mode { mode });
                live.emit(TurnEvent::Done {
                    stop_reason: stop_reason_label(&outcome.stop_reason),
                    model: Some(outcome.model.clone()),
                    reasoning_effort: outcome.reasoning_effort.clone(),
                });
            }
            Err(error) => {
                live.emit(TurnEvent::Mode { mode });
                live.emit(TurnEvent::Error {
                    message: error.to_string(),
                });
            }
        }
    }
    drop(orch);
    live.busy.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use myriad_wire::ModelInfo;

    use super::*;

    // No transport: run a real Write against the active checkpoint, then
    // hold the generation open until the daemon delivers cancellation.
    struct PendingWrite {
        ctx: ToolContext,
        written: tokio::sync::Notify,
    }

    impl Provider for PendingWrite {
        fn name(&self) -> &str {
            "pending-write"
        }

        fn stream<'a, 'f>(
            &'a self,
            _: myriad_wire::ChatRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = myriad_wire::Result<myriad_wire::EventStream>>
                    + Send
                    + 'f,
            >,
        >
        where
            'a: 'f,
            Self: 'f,
        {
            Box::pin(async move {
                let result = ToolRegistry::core()
                    .execute(
                        &self.ctx,
                        "Write",
                        json!({"path":"note.txt","content":"after"}),
                    )
                    .await;
                assert!(!result.is_error, "{}", result.content);
                self.written.notify_one();
                std::future::pending().await
            })
        }
    }

    #[tokio::test]
    async fn cancelled_live_turn_reverts_after_reopen_and_next_turn_follows_disk() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("note.txt");
        std::fs::write(&file, "before").unwrap();
        let store = SessionStore::new(ws.join("sessions"));
        let mut tree = store.new_session_in(Some(ws)).unwrap();
        let parent = tree.append(myriad_wire::Message::user("keep")).unwrap();
        let sid = tree.id().to_owned();
        let ctx = ToolContext::new(ws)
            .with_checkpoints(myriad_tools::CheckpointStore::new(ws.join("checkpoints")));
        let provider = Arc::new(PendingWrite {
            ctx: ctx.clone(),
            written: Default::default(),
        });
        let make_agent = |tree| {
            Agent::new(
                provider.clone(),
                ToolRegistry::core(),
                ctx.clone(),
                AgentOptions::new("test"),
            )
            .with_session(tree)
        };
        let live = Arc::new(LiveSession {
            session_id: sid.clone(),
            store: store.clone(),
            workspace: ws.to_owned(),
            config: Config::default(),
            provider_config: ProviderConfig::preset("deepseek").unwrap(),
            orchestrator: Arc::new(Mutex::new(Orchestrator::new(
                make_agent(tree),
                Guardrails::default(),
            ))),
            swarm_monitor: Default::default(),
            cancel_tx: watch::channel(0).0,
            busy: Default::default(),
            events: Default::default(),
            next_seq: Default::default(),
            unresolved: Default::default(),
            tx: broadcast::channel(16).0,
        });
        let manager = SessionManager::new(store.clone());
        manager
            .sessions
            .lock()
            .await
            .insert(sid.clone(), live.clone());
        let wait_idle = || async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while live.busy.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(live.events.lock().unwrap().back(),
                Some((_, TurnEvent::Done { stop_reason, .. })) if stop_reason == "interrupted"));
        };

        // No yield between start and cancel: the receiver does not yet exist.
        manager.start_turn(ws, &sid, "skip".into()).await.unwrap();
        assert!(manager.cancel_turn(&sid).await);
        wait_idle().await;
        assert_eq!(store.open(&sid).unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");

        let write_then_cancel = |message: &'static str| async {
            manager.start_turn(ws, &sid, message.into()).await.unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                provider.written.notified(),
            )
            .await
            .unwrap();
            assert!(manager.cancel_turn(&sid).await);
            wait_idle().await;
        };
        write_then_cancel("change note").await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
        let mut local = make_agent(store.open(&sid).unwrap());
        let id = local.session().user_turns().last().unwrap().node_id.clone();
        assert_eq!(local.session().checkpoint_for(&id).unwrap().files.len(), 1);
        local.revert_to_user_node(&id).unwrap();
        assert_eq!(store.open(&sid).unwrap().cursor(), Some(parent.as_str()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        local.unrevert().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
        assert_eq!(store.open(&sid).unwrap().user_turns().len(), 2);
        local.revert_to_user_node(&id).unwrap();

        write_then_cancel("new branch").await;
        let mut local = make_agent(store.open(&sid).unwrap());
        let turns = local.session().user_turns();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].parent_id.as_deref(), Some(parent.as_str()));
        assert_eq!(turns[1].prompt, "new branch");
        let history = local.history();
        local
            .compaction_mut()
            .fold(&history, 0, 0, "summary")
            .unwrap();
        local.persist_compaction().unwrap();
        let mut orch = live.orchestrator.lock().await;
        live.refresh_session(&mut orch).unwrap();
        assert_eq!(orch.agent().compaction(), local.compaction());
        drop(orch);
        // A slow subscriber can recover from the ring until its cursor expires.
        let cursor = live.next_seq.load(Ordering::SeqCst) as usize;
        let (_, mut rx, _) = manager.subscribe(&sid, cursor, None).await.unwrap();
        for _ in 0..32 {
            live.emit(TurnEvent::Text { text: "x".into() });
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let (backlog, _, _) = manager.subscribe(&sid, cursor, None).await.unwrap();
        assert_eq!(backlog.len(), 32);
        assert_eq!(backlog[0].0, cursor);
        for _ in 0..MAX_BUFFERED_EVENTS {
            live.emit(TurnEvent::Text { text: "y".into() });
        }
        let poll = manager.poll_events(&sid, cursor).await.unwrap();
        assert_eq!(poll["snapshot_required"], true);
        assert_eq!(
            poll["events"].as_array().unwrap().len(),
            MAX_BUFFERED_EVENTS
        );
    }

    #[test]
    fn validate_retains_effort_on_empty_catalog() {
        assert_eq!(
            validate_reasoning_effort(Some(" HIGH "), &[], "any-model").as_deref(),
            Some("high")
        );
    }

    #[test]
    fn validate_retains_effort_when_model_not_in_catalog() {
        let catalog = vec![ModelInfo::new("other").with_reasoning_efforts(["low"])];
        assert_eq!(
            validate_reasoning_effort(Some("high"), &catalog, "missing").as_deref(),
            Some("high")
        );
    }

    #[test]
    fn validate_drops_effort_when_listed_model_has_empty_efforts() {
        let catalog = vec![ModelInfo::new("m")];
        assert_eq!(validate_reasoning_effort(Some("high"), &catalog, "m"), None);
    }

    #[test]
    fn validate_drops_unsupported_effort_and_keeps_supported() {
        let catalog = vec![ModelInfo::new("m").with_reasoning_efforts(["low", "high"])];
        assert_eq!(validate_reasoning_effort(Some("max"), &catalog, "m"), None);
        assert_eq!(
            validate_reasoning_effort(Some(" High "), &catalog, "m").as_deref(),
            Some("high")
        );
        assert_eq!(validate_reasoning_effort(None, &catalog, "m"), None);
    }

    #[test]
    fn validated_spec_rejects_blank_model_and_normalizes_effort() {
        let blank = json!({ "model": "  ", "reasoning_effort": "high" });
        let mut params = serde_json::Map::new();
        params.insert("planner".into(), blank);
        let params = Value::Object(params);
        assert!(validated_spec(&params, "planner").is_err());

        let ok = json!({ "model": " m ", "reasoning_effort": " HIGH " });
        let mut params = serde_json::Map::new();
        params.insert("planner".into(), ok);
        let params = Value::Object(params);
        let spec = validated_spec(&params, "planner").unwrap().unwrap();
        assert_eq!(spec.model, "m");
        assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
        assert!(validated_spec(&params, "executor").unwrap().is_none());
    }

    #[test]
    fn paths_same_handles_dot_segments() {
        assert!(paths_same(
            Path::new("/tmp/ws/a/../b"),
            Path::new("/tmp/ws/b")
        ));
        assert!(!paths_same(Path::new("/tmp/ws-a"), Path::new("/tmp/ws-b")));
    }
}
