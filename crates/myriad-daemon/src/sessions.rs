//! Live resident sessions inside `myriadd` with pub/sub TurnEvent streaming.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use myriad_core::agent::{Agent, AgentEvent, AgentOptions};
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::orchestrator::{
    Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, OrchestratorError,
};
use myriad_core::prompt::{SystemPrompt, discover_primary_agents, discover_project_rules};
use myriad_core::session::{SessionStore, SessionTree};
use myriad_core::stream::{TurnEvent, stop_reason_label};
use myriad_core::subagent::SubagentTool;
use myriad_swarm::{
    SwarmMode, SwarmMonitor, SwarmSnapshot, SwarmTool, WorkerModelResolver, build_swarm_directive,
};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, watch};

const MAX_BUFFERED_EVENTS: usize = 4000;

/// One active resident session hosted by `myriadd`.
pub struct LiveSession {
    pub workspace: PathBuf,
    pub config: Config,
    pub provider_config: ProviderConfig,
    pub orchestrator: Arc<Mutex<Orchestrator>>,
    pub swarm_monitor: Arc<StdMutex<Option<SwarmMonitor>>>,
    pub cancel_tx: watch::Sender<u64>,
    pub busy: Arc<AtomicBool>,
    pub events: Arc<StdMutex<Vec<TurnEvent>>>,
    pub tx: broadcast::Sender<(usize, TurnEvent)>,
}

impl LiveSession {
    fn emit(&self, event: TurnEvent) {
        let seq = {
            let mut buf = self.events.lock().unwrap();
            let seq = buf.len();
            buf.push(event.clone());
            if buf.len() > MAX_BUFFERED_EVENTS {
                let excess = buf.len() - MAX_BUFFERED_EVENTS;
                buf.drain(..excess);
            }
            seq
        };
        let _ = self.tx.send((seq, event));
    }
}

/// Manages resident live sessions across workspaces.
#[derive(Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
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
            return Ok(existing);
        }

        let live = build_live_session(workspace, session_id)?;
        let mut map = self.sessions.lock().await;
        if let Some(existing) = map.get(session_id).cloned() {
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
        let live = self.get_or_load(workspace, session_id).await?;
        if live
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            anyhow::bail!("session `{session_id}` turn already in progress");
        }

        let start_seq = live.events.lock().unwrap().len();
        let live_bg = Arc::clone(&live);
        tokio::spawn(async move {
            run_live_turn(live_bg, message).await;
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
        let next = live.cancel_tx.borrow().wrapping_add(1);
        let _ = live.cancel_tx.send(next);
        true
    }

    pub async fn poll_events(&self, session_id: &str, since: usize) -> Option<Value> {
        let live = self.get(session_id).await?;
        let (slice, next) = {
            let buf = live.events.lock().unwrap();
            let start = since.min(buf.len());
            (buf[start..].to_vec(), buf.len())
        };
        let busy = live.busy.load(Ordering::SeqCst);
        let (mode, model, orch_enabled, planner, executor) = match live.orchestrator.try_lock() {
            Ok(orch) => (
                orch.mode().to_string(),
                orch.agent().model().to_string(),
                orch.is_enabled(),
                orch.planner_slot().display_label(),
                orch.executor_slot().display_label(),
            ),
            Err(_) => (
                "busy".to_string(),
                String::new(),
                false,
                String::new(),
                String::new(),
            ),
        };
        Some(json!({
            "session_id": session_id,
            "events": slice,
            "next": next,
            "busy": busy,
            "mode": mode,
            "model": model,
            "orch_enabled": orch_enabled,
            "planner": planner,
            "executor": executor,
        }))
    }

    pub async fn subscribe(
        &self,
        session_id: &str,
        since: usize,
    ) -> Option<(
        Vec<(usize, TurnEvent)>,
        broadcast::Receiver<(usize, TurnEvent)>,
        bool,
    )> {
        let live = self.get(session_id).await?;
        let rx = live.tx.subscribe();
        let backlog = {
            let buf = live.events.lock().unwrap();
            let start = since.min(buf.len());
            buf.iter()
                .enumerate()
                .skip(start)
                .map(|(i, ev)| (i, ev.clone()))
                .collect::<Vec<_>>()
        };
        let busy = live.busy.load(Ordering::SeqCst);
        Some((backlog, rx, busy))
    }

    pub async fn configure_orch(
        &self,
        workspace: &Path,
        session_id: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        let live = self.get_or_load(workspace, session_id).await?;
        let mut orch = live
            .orchestrator
            .try_lock()
            .map_err(|_| anyhow::anyhow!("session turn in progress"))?;
        let resilience = live.config.limits.resilience();

        if let Some(enabled) = params.get("enabled").and_then(Value::as_bool) {
            orch.set_enabled(enabled);
            if enabled {
                orch.set_mode(Mode::Plan);
            }
        }
        if let Some(mode) = params.get("mode").and_then(Value::as_str) {
            match mode {
                "plan" => orch.set_mode(Mode::Plan),
                "execute" => orch.approve_plan(),
                other => anyhow::bail!("unknown mode `{other}`"),
            }
        }
        if let Some(raw) = params.get("planner").and_then(Value::as_str) {
            let slot = resolve_slot(&live.config, &live.provider_config, &resilience, raw)?;
            orch.set_planner(slot);
        }
        if let Some(raw) = params.get("executor").and_then(Value::as_str) {
            let slot = resolve_slot(&live.config, &live.provider_config, &resilience, raw)?;
            orch.set_executor(slot);
        }
        if let Some(raw) = params.get("model").and_then(Value::as_str) {
            let slot = resolve_slot(&live.config, &live.provider_config, &resilience, raw)?;
            orch.set_active_slot(slot);
        }
        let mut agent_name = orch.agent().session().meta().agent.clone();
        if let Some(req_agent) = params.get("agent").and_then(Value::as_str) {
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
            orch.agent_mut().set_system(sys.render());
            agent_name = Some(def.name);
        }
        let _ = orch.sync_session_meta(agent_name.as_deref(), None);
        Ok(json!({
            "ok": true,
            "session_id": session_id,
            "orch_enabled": orch.is_enabled(),
            "mode": orch.mode().to_string(),
            "model": orch.agent().model(),
            "planner": orch.planner_slot().display_label(),
            "executor": orch.executor_slot().display_label(),
            "agent": agent_name.unwrap_or_else(|| "build".into()),
        }))
    }

    pub async fn swarm_snapshot(&self, session_id: &str) -> Option<SwarmSnapshot> {
        let live = self.get(session_id).await?;
        let mon = live.swarm_monitor.lock().ok()?.clone()?;
        Some(mon.snapshot())
    }
}

fn build_live_session(workspace: &Path, session_id: &str) -> anyhow::Result<Arc<LiveSession>> {
    let config = Config::load_default()?;
    let (_pname, provider_config) = config.selected_provider_or_preset()?;
    let resilience = config.limits.resilience();
    let provider: Arc<dyn Provider> = Arc::from(provider_config.build_with(resilience.clone())?);
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let store = SessionStore::for_workspace(workspace);
    let path = store.path_for(session_id)?;
    let tree = SessionTree::open(path)?;
    let meta = tree.meta().clone();

    let profile_dirs = vec![workspace.join("profiles")];
    let mut tools = ToolRegistry::core();
    tools.push(Box::new(SubagentTool::new(
        Arc::clone(&provider),
        &model,
        profile_dirs.clone(),
    )));

    let mut system = SystemPrompt::new();
    if let Some(agent_name) = meta.agent.as_deref()
        && let Some(def) = discover_primary_agents(workspace)
            .into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(agent_name))
    {
        system = system.base(def.prompt);
    }
    if let Some(rules) = discover_project_rules(workspace) {
        system = system.project_rules(rules);
    }
    system = system.dynamic(format!("Workspace: {}", workspace.display()));

    let mut options = AgentOptions::new(&model);
    options.system = system.render();
    let agent = Agent::new(
        Arc::clone(&provider),
        tools,
        ToolContext::new(workspace),
        options,
    )
    .with_session(tree);

    let mut orch = Orchestrator::new(agent, Guardrails::default()).with_enabled(meta.orch_enabled);
    if let Some(raw) = meta.planner.as_deref()
        && let Ok(slot) = resolve_slot(&config, &provider_config, &resilience, raw)
    {
        orch.set_planner(slot);
    }
    if let Some(raw) = meta.executor.as_deref()
        && let Ok(slot) = resolve_slot(&config, &provider_config, &resilience, raw)
    {
        orch.set_executor(slot);
    }
    if !orch.is_enabled()
        && let Some(raw) = meta.model.as_deref()
        && let Ok(slot) = resolve_slot(&config, &provider_config, &resilience, raw)
    {
        orch.set_active_slot(slot);
    }

    let r_cfg = config.clone();
    let r_pcfg = provider_config.clone();
    let r_res = resilience.clone();
    let resolver: WorkerModelResolver =
        Arc::new(move |raw: &str| resolve_slot(&r_cfg, &r_pcfg, &r_res, raw));
    let swarm_tool = SwarmTool::new(
        workspace,
        provider,
        &model,
        profile_dirs,
        orch.plan_mode_flag(),
    )?
    .with_model_resolver(resolver)
    .with_active_slot(orch.active_slot());
    let swarm_monitor = swarm_tool.monitor();
    orch.agent_mut()
        .tools_mut()
        .insert_or_replace(Box::new(swarm_tool));

    let (cancel_tx, _) = watch::channel(0u64);
    let (tx, _) = broadcast::channel(512);
    Ok(Arc::new(LiveSession {
        workspace: workspace.to_path_buf(),
        config,
        provider_config,
        orchestrator: Arc::new(Mutex::new(orch)),
        swarm_monitor: Arc::new(StdMutex::new(Some(swarm_monitor))),
        cancel_tx,
        busy: Arc::new(AtomicBool::new(false)),
        events: Arc::new(StdMutex::new(Vec::new())),
        tx,
    }))
}

fn resolve_slot(
    config: &Config,
    base_pcfg: &ProviderConfig,
    resilience: &myriad_wire::resilience::Resilience,
    raw: &str,
) -> anyhow::Result<ModelSlot> {
    let spec = ModelSpec::parse(raw)?;
    let pcfg = match spec.provider.as_deref() {
        Some(pname) => config
            .providers
            .get(pname)
            .cloned()
            .or_else(|| ProviderConfig::preset(pname))
            .ok_or_else(|| anyhow::anyhow!("unknown provider `{pname}`"))?,
        None => base_pcfg.clone(),
    };
    let (prov, _, _) = pcfg.build_for_model(&spec.model, &[], resilience.clone())?;
    Ok(ModelSlot::new(Arc::from(prov), spec.model).with_effort(spec.reasoning_effort))
}

async fn run_live_turn(live: Arc<LiveSession>, message: String) {
    let mut cancel_rx = live.cancel_tx.subscribe();
    let _ = cancel_rx.borrow_and_update();

    let mut orch = live.orchestrator.lock().await;
    orch.begin_user_turn();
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

    for handoff_round in 0..=2 {
        let round_res = {
            let live_ref = Arc::clone(&live);
            let mut forward = move |event: AgentEvent| live_ref.emit(TurnEvent::from_agent(event));
            tokio::select! {
                _ = cancel_rx.changed() => None,
                res = async {
                    if is_plan_prefix {
                        orch.plan(&current_prompt, &mut forward).await
                    } else {
                        orch.turn(&current_prompt, &mut forward).await
                    }
                } => Some(res),
            }
        };
        let Some(res) = round_res else {
            orch.on_user_interrupt();
            interrupted = true;
            break;
        };
        result = res;
        if let Err(err) = &result {
            let guardrail_tripped = matches!(
                err,
                OrchestratorError::StepLimit { .. } | OrchestratorError::FailureLimit { .. }
            );
            if guardrail_tripped && orch.is_enabled() && handoff_round < 2 {
                live.emit(TurnEvent::Mode {
                    mode: orch.mode().to_string(),
                });
                current_prompt = "Review the guardrail pause above, inspect what was completed, and either hand off a corrected continuation plan via `exit_plan_mode` or report the block to the user.".into();
                is_plan_prefix = false;
                continue;
            }
            break;
        }
        if orch.is_enabled()
            && handoff_round < 2
            && let Some(next_mode) = orch.take_last_handoff()
        {
            live.emit(TurnEvent::Mode {
                mode: next_mode.to_string(),
            });
            current_prompt = match next_mode {
                Mode::Execute => {
                    "Plan approved. Execute the plan in order and verify each check.".into()
                }
                Mode::Plan => {
                    "Review the execution report above and provide an updated continuation plan or final answer.".into()
                }
            };
            is_plan_prefix = false;
            continue;
        }
        break;
    }

    if !interrupted {
        orch.finish_user_turn();
    }
    let agent_name = orch.agent().session().meta().agent.clone();
    let _ = orch.sync_session_meta(agent_name.as_deref(), swarm_flag);

    let mode = orch.mode().to_string();
    if interrupted {
        live.emit(TurnEvent::Mode { mode });
        live.emit(TurnEvent::Error {
            message: "Turn interrupted".into(),
        });
    } else {
        match result {
            Ok(outcome) => {
                live.emit(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                });
                live.emit(TurnEvent::Mode { mode });
                live.emit(TurnEvent::Done {
                    stop_reason: stop_reason_label(&outcome.stop_reason),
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
